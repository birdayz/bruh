# Durable execution: formal audit

Correctness initiative, tracking issue
[#95](https://github.com/birdayz/bruh/issues/95). Auditor: `audit-durable`.
Advisory: nothing in `crates/` or `docs/` was changed.

- Code audited: `origin/main` at `05f323f7`.
- **Two models, two branches.** Sections 1 to 8 are the audit of that code, and
  the Lean tree on this branch (`audit/audit-durable`) models it: every theorem
  there is about today's code, the two counterexamples included. The model of
  the code *with the fixes for #96 and #97*, as designed by `fix-96-97`, is on
  branch `audit/audit-durable-fixed` (`bcb47b68`): section 10. Section 9 (draft
  spec text) is written for the fixed code; the spec PR takes from it only what
  is true today.
- Lean: `proofs/Bruh/Durable.lean` and `proofs/Bruh/Durable/*.lean`
  (namespace `Bruh.Durable`), Lean 4.37.1, no Mathlib, no dependencies, the
  scaffold shared with the other auditors (`proofs/lakefile.toml`,
  `proofs/lean-toolchain`). On this branch: 11 modules, about 2600 lines, 85
  theorems, no `sorry`, 42 headline theorems guarded. On
  `audit/audit-durable-fixed`: 12 modules, 86 theorems, 48 guarded.
  `Bruh/Durable.lean` checks with `#guard_msgs` that each headline theorem
  depends on Lean's standard axioms only. Every definition cites the code it
  models as `crates/…/file.rs:LINE` at the audited commit, or is marked
  "Proof-side". Build:
  `cd proofs && lake build` (a clean build takes about a minute and a half of
  CPU time, nearly all of it the invariant in `Safety.lean`; no warnings).
- Reproductions: `audit/durable/repro/` (throwaway tests, run in a scratch copy
  of the repository; how to run them is in its `README.md`).

## 1. Summary

| Property asked for | Result |
|---|---|
| Partially written journal entries are detected and recovered | **Proved** (`Journal.reopen_prefix`, `reopen_after_crash`, `reopen_idempotent`, `replay_whole_batches`); codec assumptions checked against the real codec |
| Replay is deterministic and idempotent | **Proved** (`D.run_append`, `fold_deterministic`, `recover_twice`, `replay_ending_settles`); two phase exceptions (`Phase.silent_step_differs`, `Phase.reasoning_only_differs`) |
| A tool call is executed at most once across crashes | **Proved** for effectful and supervised calls under assumption A-eff (`at_most_once_effectful`, `at_most_once_detached`); **refuted** without it: finding F1 (`ran_there_then_here`, reproduced) |
| Exactly once where claimed (input acceptance) | **Proved** (`Inbox.accepted_once`, `Inbox.never_lost`, `Inbox.queue_is_unaccepted_store`) |
| No acknowledged result is lost | **Proved** for what reaches the model's history (`Reach.refines`, `honest_result`, journal theorems); not true of everything shown or handed over elsewhere: F4, F5, and issues #107/#108 of the loop audit |
| Resumed sessions continue from a consistent state | **Proved** (`Reach.inv` is preserved by every recovery, `started_if_ran`, `nothing_survives_exit`, `Phase.recovered_eq_live`); **refuted** for the execution target: F1 |
| Background tasks lost in a restart are reported, never silently dropped | **Proved** on the journal's side under two batch hypotheses (`Tasks.task_never_dropped`, `open_task_is_held`, `told_once`, `spool_kept_while_open`); the hypotheses are **refuted** by the lifecycle audit (its G1, G2) and F4 |
| Crash loops are bounded | **Proved** when the executor dies in the provider request (`provider_crash_loop_bounded`, `provider_crash_loop_ends`); **refuted** when it dies in a call that is run again: F2 (`rerun_crash_loop_unbounded`, reproduced) |
| Write ahead; honest results; terminal is terminal | **Proved** (`write_ahead`, `honest_result`, `lost_only_started_effectful`, `cut_off_only_detached`, `terminal_stable`, `complete_at_rest`) |
| Liveness | **Proved** under explicit fairness: every open call is answered (`calls_answered`), a journal without an executor can be taken (`recovery_enabled`), an answered turn can end (`turn_can_end`). **Unproven**: that the turn as a whole settles, which also needs the provider and the working index (F3) |

Findings:

| | Severity | Finding | Status |
|---|---|---|---|
| F1 | high | Recovery runs a call of an attached (remote) agent again on the controller | reproduced; [#96](https://github.com/birdayz/bruh/issues/96) |
| F2 | medium | The resume bound never triggers when recovery reruns a call | reproduced; [#97](https://github.com/birdayz/bruh/issues/97) |
| F3 | low | Working index: three ways a journal that needs work is not listed | (a) and (c) reproduced, (b) by reading; [#98](https://github.com/birdayz/bruh/issues/98) |
| F4 | low | `TaskSettled` and the spool removal can be journaled before the result of the collect that justifies them | by reading; [#114](https://github.com/birdayz/bruh/issues/114); the lifecycle audit owns the task fact queue |
| F5 | low | Results of a parallel group are durable only when the whole group has returned, though shown at once | by reading; [#114](https://github.com/birdayz/bruh/issues/114) |
| F6 | info | A supervised command whose spool cannot be created runs unsupervised and is run again after a crash | by reading; [#114](https://github.com/birdayz/bruh/issues/114) |
| F7 | info | macOS: a reattached supervisor is recognised by its process group id alone | by reading; [#114](https://github.com/birdayz/bruh/issues/114) |
| F8 | info | Reloading the current journal forgets a queued agent message's durable entry before its restored copy is accepted | by reading; [#114](https://github.com/birdayz/bruh/issues/114) |

## 2. What was modelled

Every definition in the Lean files carries the `file:line` of the code it
models. In short:

| Module | Models | Code |
|---|---|---|
| `Journal` | the journal file as bytes: one line per `append_records`, the scan, truncation of a torn tail, flattening of batches | `crates/session-store/src/journal.rs:231-265, 389-497, 160-191`; `file_writer.rs:134-145` |
| `Fold` | `Durable::fold` verbatim, plus the two things recovery reads from history (open calls, answer owed) | `crates/core/src/durable.rs:38-203, 253-262`; `state.rs:230-250, 452-470` |
| `Machine` | one agent's executor: accept, model step, `CallsStarted` per group, invoke, supervised commands and their spools, results committed after the group, end, stop, exit (with or without hand-off), the four recoveries, attach | `crates/core/src/agent.rs:716-775, 1073-1172, 1428-1475, 2083-2271, 2825-2934, 3139-3192`; `tools/bash.rs:462-552`; `spool.rs:248-259` |
| `Safety` | a 28-part inductive invariant over `Machine` and the guarantees that follow | |
| `Replay` | two recoveries in a row | `agent.rs:1073-1172` |
| `CrashLoop` | restarts with nothing done in between | `durable.rs:139-149, 201-203`; `agent.rs:2092-2095` |
| `Target` | a call whose effect class depends on the attachment | `crates/computers/src/lib.rs:1453-1458` |
| `Phase` | `State`'s phase transitions against `State::recovered` | `crates/core/src/state.rs:230-250, 313-429, 452-470` |
| `Inbox` | the durable inbox: put, accept, forget, discard, exit, restore | `crates/core/src/inbox.rs:770-797, 856-895`; `agent.rs:2825-2934, 3197-3212`; `session-store/src/inbox.rs:189-247` |
| `Tasks` | the journal's side of background tasks across a restart | `durable.rs:165-181`; `agent.rs:800-878`; `task.rs:266-281, 788-866, 1185-1265, 1450-1472` |
| `Liveness` | a progress measure over `Machine` | |

The model is of one journal with one executor at a time. Messaging between
agents, the live task table and configuration are other audits' areas
(`Bruh.Loop`, `Bruh.Lifecycle`, `Bruh.Config`); section 8 says where they touch
this one.

## 3. Results in detail

### 3.1 The journal file

`reopen_prefix`: for **any** byte prefix `q` of the committed stream
`lines c rs`, `reopen c q = some (lines c (rs.take k), rs.take k)` for some
`k ≤ rs.length`: opening succeeds, leaves exactly the first `k` lines on disk,
and replays exactly their records. `reopen_after_crash` is the special case of
one interrupted append: the old journal or the old journal plus the whole new
record, nothing else. `reopen_idempotent`: reopening what a reopen left changes
nothing, so a crash during recovery is harmless. `replay_whole_batches`: the
logical journal after any crash is the concatenation of the first `k` batches.

The proofs take three facts about the codec as hypotheses (structure `Codec`):
an encoded record contains no newline; it decodes to itself; a proper non-empty
prefix of it is reported as *incomplete* (`serde_json::Error::is_eof`), not as
a record and not as malformed. They were checked against the real code
(`repro/session_store_tests_audit.rs`, test
`audit_every_prefix_of_a_journal_replays_whole_batches`): a 2611-byte journal of
12 batches (every fact, items with newlines, quotes, backslashes, control
characters, multi-byte text, JSON inside strings, a compaction) was cut at every
one of 2491 byte positions; read-only replay returned exactly the batches whose
line was complete, 483 of the cuts were also reopened for writing, left exactly
those lines, reopened again unchanged, and accepted a further append.

Not covered: damage that is not a prefix (a zero-filled tail after a power
loss on some file systems). The code refuses to open such a journal
(`journal.rs:423-427`), as `docs/specs/session.md` says; nothing is lost
silently, but the session needs a hand. A torn *header* (crash during
`FileWriter::create`) also refuses to open; no turn can have been accepted into
such a journal.

### 3.2 The fold

`Durable::apply` is transcribed case by case (`D.apply`). `D.run_append` /
`fold_append`: folding a journal and then a batch is folding the journal with
the batch appended, which is why the state a live agent holds after a commit is
the state a later executor rebuilds. The fields are characterised by the
journal alone:

- `fold_working`: a turn is running iff the last turn boundary is `TurnStarted`;
  a journal with no facts is not working.
- `fold_owed`: a reply to request `id` is owed to `src` iff the last
  `RequestAccepted`/`Replied` fact about `id` is `RequestAccepted` from `src`.
  `fold_held_owed`: a held request is an owed one. (The loop audit uses these as
  its assumption D2.)
- `fold_accepted`: an input id is accepted iff some `InputAccepted` names it;
  never undone.
- `fold_ever`, `run_attempts_le`: the call ids ever named by `CallsStarted`; the
  attempt count never exceeds the largest `Resumed` recorded.

### 3.3 The executor: safety

`Reach.refines`: in every reachable state the durable state the transitions
read is `fold journal`. `Step.inv` / `Reach.inv`: the invariant holds in every
reachable state, under the assumption `Stable eff` (A-eff, below). From it:

- `write_ahead`: a call whose effect was ever started is named by a
  `CallsStarted` in the journal.
- `at_most_once_effectful`, `at_most_once_detached`: an effectful call's effect,
  and a supervised command, are started at most once, whatever the exits.
- `started_if_ran`: an unanswered call that was started is in the fold's
  `started` set, so `Recover::of` sees it as started.
- `honest_result`: a call answered with the tool's own result was run.
  `lost_only_started_effectful`: only a started effectful call is answered
  `LOST`. `cut_off_only_detached`.
- `attempts_bounded`, `complete_at_rest`, `nothing_survives_exit`,
  `terminal_stable`.

*No acknowledged result is lost*, in this sense: a result is acknowledged when
its batch is committed (`commit_state` installs the new state only after
`append_records` returned, `agent.rs:3170-3182`); a committed batch survives
any crash whole (3.1); and the history the provider is sent is the fold of the
journal (`Reach.refines`). What is merely shown (F5), handed to another agent
in memory (#107, #108) or consumed by a collect (F4) is not covered.

Read-only and idempotent calls are run again by design; the model puts no bound
on them (the TLA+ model's "key applied once" has no counterpart in the code:
divergence D4).

`Replay.recover_twice`: a second recovery, of the journal that already holds
the first one's batch, answers nothing more, changes no answer, and runs the
same calls again. `replay_ending_settles`: after a replay that ended the turn
the journal folds to rest with complete history, so another replay writes
nothing.

### 3.4 The executor: progress

Assumptions, named in `Liveness.lean`: a live executor takes a step whenever
one is enabled (F-exec); an invoked tool returns (F-tool); a running supervised
command ends and records its exit (F-proc); from some point on the executor
does not exit and nobody stops the turn (F-exit); a journal without an executor
gets one (F-restart).

- `internal_decreases`: every step that needs neither the provider nor new
  input (start a group, invoke, adopt, a command ending, a tool returning,
  commit a result) strictly lowers the measure `mu`.
- `quiescent_complete`: when no such step is enabled and the executor is alive,
  no call is unanswered.
- `calls_answered`: so in any run that takes an internal step whenever one is
  enabled, within `mu` steps every call has its result in the journal.
- `recovery_enabled`: from any reachable state without an executor, one of the
  four recoveries applies.
- `turn_can_end`: with every call answered and no answer owed, `TurnEnded(Done)`
  is committed.

Not proved: that the turn settles. Between tool phases it waits on the
provider, which is outside the model, and F-restart assumes the next executor
*finds* the journal; F3 shows three ways it does not.

### 3.5 Phase, inbox, tasks

`Phase.recovered_eq_live`: after every accepted input, provider response and
tool result, the phase `State::recovered` derives from history is the phase the
live `State` is in, provided a response that leaves no call open ends with an
assistant message. Where they differ (`silent_step_differs`,
`reasoning_only_differs`): after `provider_silent`, and after a response of
reasoning only, the live agent is at rest and the recovered one asks the
provider again; a stop policy that was being checked is not checked again.
Harmless here (one more request), but see #108 of the loop audit for what the
silent step does to an answer.

`Inbox.accepted_once`, `never_lost`, `queue_is_unaccepted_store`: an entry
enters history at most once; an entry that was put is accepted, explicitly
discarded, or still in the store; and a live executor's queue holds exactly the
stored entries the journal has not accepted, which is what a restart restores
(the loop audit's assumption D1). Order is not modelled: the store sorts by
`(seq, id)` with `seq` wall-clock nanoseconds, strictly increasing within one
process only (`core/src/inbox.rs:1732-1746`).

`Tasks.task_never_dropped`, `open_task_is_held`, `told_once`,
`spool_kept_while_open`, `owed_notice_needs_work`: a task the journal started
is still open in it, or its end is in history (a notice naming it, the result
of collecting it, the model's cancel); whoever has the journal open holds every
open task, reattached or lost; a completion or loss is announced at most once;
the spool of an open supervised task is still there. These assume that the
facts ride in the batches the specification says (H-receipt, H-report). The
lifecycle audit shows the live table does not always release them so (its G1:
`TaskStarted` never journaled for a task started by a background script; G2:
`TaskSettled` before `TaskStarted`), and F4 is a third case.

## 4. Findings

### F1 (high): a call of an attached agent is run again on the controller

Issue [#96](https://github.com/birdayz/bruh/issues/96).

`Agent::replay_continuing` decides what to do with an open call from
`Recover::of(fold.started.contains(id), catalog.effect(name))`
(`crates/core/src/agent.rs:1150`). The effect class is the catalog's *now*, by
tool name. For `bash`, `read`, `write`, `edit` the tool is `Routed`, whose
`effect` answers for the agent's current attachment
(`crates/computers/src/lib.rs:1453-1458`): effectful when attached, the local
tool's class when not. Attachment is not persisted
(`docs/specs/computers.md`: "Attachment lives in the session's process. Nothing
about it is persisted"). So after any exit the agent is on `local`, a `bash`
call that ran on the attached computer is classified `Detached`, `Recover::of`
says `Run`, the call has no local spool, "no spool" is read as "never started"
(`spool.rs:14-15`, `bash.rs:486-493`), and the command is started on the
controller, before the model's next step.

Trace (model: `Target.ran_there_then_here`; with `eff true c = effectful`,
`eff false c = detached` a state with `runs c = 2`, `remote c = 1`,
`att = false` is reachable):

1. `attach true`: `compute.attach` (volatile).
2. `accept`, `step [c]`: the model asks for `bash`.
3. `startGroup [c]`: `CallsStarted {ids: [c]}` (`agent.rs:2092-2095`).
4. `launch c` with `att = true`: `Routed::run` → `remote_bash` → the computer
   runs it (`computers/src/lib.rs:1510-1512`). No spool.
5. `crash`: the daemon restarts, or bruh dies.
6. `recoverContinue []`: `effect("bash")` is `Detached`; nothing is answered
   lost; `rerun = [c]`.
7. `startGroup [c]`, `spawn c` with `att = false`: `Bash::run` finds
   `Found::Fresh` and starts the command on the controller.

Reproduction (`repro/computers_src_tests_audit.rs`): an agent attached to a
fake computer is given `bash "touch <dir>/ran-on-the-controller"`; the future
is dropped while the computer runs it (its exec count is 1); a fresh catalog and
agent recover the journal. Output:

```
remote computer runs: touch /tmp/.tmpFMm2Z6/ran-on-the-controller
recovery: rerun ["c1"], lost []
note to the model: [bruh restarted] ... - Run again, because they had not started or are safe to repeat: bash (c1).
result of c1: error=false computer=Some("local") output="(no output)"
```

and the file exists on the controller. It contradicts RFC 0035 ("Nothing that
is unsafe to repeat runs twice") and `computers.md` ("no fallback to the
controller"; "its calls are refused, never run locally"). The same root cause
reaches further:

- a call that had *not* started is also run again, locally;
- `write` is idempotent locally, so a cut-off `write` of an attached agent
  writes the file on the controller;
- every later call of the resumed turn runs locally while the model's history
  says it attached a computer;
- any other way the catalog's answer changes between run and recovery breaks
  A-eff the same way (an MCP server whose hints changed; a tool registered
  under the same name with another class).

`reattach_tasks` already refuses this for background tasks: it reattaches only
when the spool is in this journal's `.calls` and the arguments name no computer
(`agent.rs:840-849`, `docs/specs/lifecycle.md`). Foreground calls have no such
guard.

Minimal fix: (1) in `replay_continuing`, answer a *started* call of a detached
tool as lost unless its spool directory exists (the `ran_here` test of
`reattach_tasks`); that alone ends the double execution. (2) Journal where calls
run, for instance the resolved computer in `CallsStarted` or a fact on
attach/detach, and have recovery bring the agent back "attached, not connected"
so that its calls are refused, as `computers.md` already specifies for a revoked
computer; that ends the wrong-machine rerun of unstarted calls and of `write`.

### F2 (medium): the resume bound never triggers when recovery reruns a call

Issue [#97](https://github.com/birdayz/bruh/issues/97).

RFC 0035: "A turn resumed `MaxAttempts` (3) times without a progress fact ends
`Failed: kept crashing` ... With unbounded crashes this still terminates,
because progress facts are finite." The rerun of a call goes through
`run_calls`, which commits `CallsStarted` again (`agent.rs:1712-1717`,
`2092-2095`), and `Durable::apply` sets `attempts = 0` on every `CallsStarted`
(`durable.rs:139-142`). So if the host dies each time it reruns a call that is
safe to repeat (read-only, idempotent, or a supervised command being
reattached), every recovery is attempt 1.

Model: `rerun_crash_loop_unbounded`: for every `n` there is a reachable state
in which a read-only or idempotent call has been started `n + 1` times, the
turn is working and the attempt count is 0. Contrast
`provider_crash_loop_bounded` / `provider_crash_loop_ends`: dying in the
provider request is bounded, each restart counts, and the fourth recovery ends
the turn.

Reproduction (`repro/core_agent_tests_durable_append.rs`,
`audit_a_crash_loop_in_a_rerun_call_is_never_bounded`): ten rounds of recover,
run until the tool is invoked, suspend. Every round prints
`resumed as attempt 1 of 3`; the journal's facts are `TurnStarted`, then
`CallsStarted {look1}`, `Resumed {1}` repeated; the fold still says
`may_resume`. The control test (`..._in_the_provider_request_is_bounded`)
prints attempts 1, 2, 3 and then "not resumed after a restart".

The TLA+ model cannot see it: its `Retry` and `Spawn` write nothing, and
`StartCall` fires once per call.

Minimal fix: count `CallsStarted` as progress only when it names a call that was
not started before (`ids.iter().any(|id| !self.started.contains(id))` in
`Durable::apply`), or do not commit it again for a rerun.

### F3 (low): a journal that needs work is not in the working index

Issue [#98](https://github.com/birdayz/bruh/issues/98) (all three parts). The index is where the
daemon looks; a journal missing from it is continued only when someone opens
the session.

(a) *Check, then forget, with no lease held.* `adopt_one` decides a listed
journal is settled (`settled`, `crates/web/src/adopt.rs:159, 187-203`: a load
and an inbox listing) and then removes its marker (`forget`, `adopt.rs:160,
206-217`). `interrupted::find` drops the writer before `forget_working`
(`crates/cli/src/interrupted.rs:36-45`). If another executor starts a turn in
between, its `set_working(true)` finds the marker already there
(`session-store/src/inbox.rs:165-171`) and the forget then removes it.
`FileInbox::unmark` has the same shape against `put`
(`inbox.rs:177-182` against `190-203`). Reproduced at the store's API
(`repro/session_store_tests_audit.rs`,
`audit_forgetting_a_settled_journal_races_with_a_turn_that_starts`): the journal
folds to a running turn and `working()` is empty.

(b) *The marker follows the fact.* `commit_state` commits the batch carrying
`TurnStarted` and only then calls `track_working` → `set_working(true)`
(`agent.rs:3170-3181`). The store's own rule is the reverse ("a marker is written
*before* the thing that makes it necessary", `session-store/src/inbox.rs:12-15`).
A turn that starts from a durable inbox entry is covered, because `put` marks
first; one that starts from input that is not kept (a runtime note, a plugin
input, a handoff, control work) is not. By reading.

(c) *An owed reply is not listed.* `sync_working_index` lists a journal for a
running turn or an owed task notice (`agent.rs:3097-3099`), not for an owed
reply, although `Durable::needs_work` counts it (`durable.rs:196-198`). When a
turn that accepted a request ends, core removes the marker; the reply is
delivered, and `Replied` recorded, by the agents host afterwards
(`crates/agents/src/lib.rs:3562-3577`). An exit in between leaves a journal that
needs an executor in no index, and if its root is idle the root is in none
either. Reproduced (`audit_a_reply_still_owed_leaves_the_working_index_with_its_turn`):
facts `TurnStarted, InputAccepted, RequestAccepted {from: root, id: 7},
TurnEnded(Done)`; the index was told `[true, false]`; `needs_work()` is true.
This is the clause RFC 0035 says the model check needs ("dropping the clause
strands the parent"). Pointer from the loop audit.

Minimal fix: (a) forget under the lease, or let `forget_working` fold the
journal itself while holding it; (b) mark before committing the batch that
starts a turn; (c) keep the journal listed while `owed` is not empty.

### F4 (low): `TaskSettled` can be journaled before the result that justifies it

Issue [#114](https://github.com/birdayz/bruh/issues/114), with F5 to F8. By
reading; not reproduced here. Collecting a task settles it at once
(`task.rs:1195`, `1250`): `TaskSettled` and the task's spools go into the table's
pending facts, and the *next* `commit_state` takes them whatever results it
carries (`task.rs:908-919`, `agent.rs:3150-3157`), then deletes the spools
(`agent.rs:3171-3180`). With one response `[c1 = bash, c2 = tasks collect T]`
(both `Parallel`, one group), the results are committed in order: the batch of
`c1` journals `TaskSettled {T}` and removes `T`'s spool while the collected
output is only in `c2`'s result, not yet committed. An exit between the two
commits leaves `T` settled, its spool gone, and `c2` answered `LOST`: the output
of a finished supervised command is gone although it was on disk a moment
earlier. A script that collects and is then moved to the background widens the
window to the script's lifetime. Same shape as the lifecycle audit's G2; it owns
the fact queue and the fix (release a task's settling fact, and remove its
spool, only with the batch that commits the collecting call's result).

### F5 (low): results of a parallel group are durable only when the group ends

`run_calls` waits for every call of a group, then commits the results in the
order asked (`agent.rs:2147-2223`), while `ToolEnd` is sent as each lands
(`agent.rs:2151-2161`). `bash`, `script`, `agents`, `read`, `sleep`, `tasks`
are `Parallel`. If the executor exits while the last call of a group still runs,
the results of the others are lost: effectful ones come back `LOST` ("may have
partly run") although they finished and their output was on screen. Safe, and
within "best effort, honestly reported", but RFC 0035's table has
`CallFinished(id, result)` per call. Either say so in the specification (D6) or
commit each result when it lands.

### F6 (info): no spool, no supervisor, and a second run

`Bash::run` falls back to an unsupervised command when the durable spool cannot
be created (`bash.rs:494-500`: "Without a spool the command runs as it always
did"). The call's `CallsStarted` is in the journal and the tool is detached, so
after an exit recovery runs it again, finds no spool, and starts it a second
time. Fail the call instead when a session has a journal but the spool cannot
be made.

### F7 (info): macOS, a supervisor recognised by its group id

On Linux `supervisor_alive` checks that the process's command line names the
spool (`spool.rs:280-287`). Elsewhere it is `group_exists(pgid)`
(`spool.rs:289-292`), so after a pid is reused a reattached call waits on, and
on a timeout or a stop signals, a process group that is not its command.

### F8 (info): reloading the current journal and a queued agent message

By reading. `Agent::resume`/`recover` on a live agent whose inbox holds another
agent's message keeps that entry as stale (`replace_session_identity`,
`core/src/inbox.rs:1122-1131`) and `restore_durable` queues the same store entry
again; draining the stale copy calls `Stored::forget` on the shared id
(`agent.rs:2863-2865`), deleting the durable file while the restored copy is
only in memory, and tells the user the input was discarded although it is then
delivered. A fresh process is exact (`Inbox.queue_is_unaccepted_store`).

## 5. The TLA+ model and the code

`docs/rfcs/0035-durable-execution/DurableExecution.tla` was not re-run; its
call and turn part was ported to Lean with the transitions the code takes.

| TLA+ | Lean | Code, and the difference |
|---|---|---|
| `Type`, `Accept` | `Step.accept`; `Inbox.Step.put/accept` | input and `TurnStarted` in one batch. TLA+ `Accept` resets the attempt count (`Progress`); the code does not (`durable.rs:183-186`), as the RFC's own implementation notes say |
| `Sample` | none | there is no `StepStarted` (RFC, implementation notes) |
| `Complete` | `Step.step`, `Step.endTurn` | |
| `StartCall` | `Step.startGroup` | one `CallsStarted` per *group*; also committed again for a rerun (F2) |
| `Execute`, `Finish` | `Step.launch`, `Step.ret`, `Step.commitResult` | results are committed after the whole group (F5) |
| `Retry` | `todo` of `recoverContinue`, then `startGroup` | TLA+ writes nothing; the code writes `CallsStarted` (F2) |
| `GiveUp` | part of `Step.recoverContinue` | same batch as `Resumed` |
| `Spawn`, `ProcRun`, `ProcExit`, `CutOff`, `Collect` | `Step.spawn`, `procExit`, `foundCutOff`, `reattach` + `ret` | spool creation and start are one step in the model |
| `Acquire` | `recoverIdle`, `recoverFail`, `recoverEnd`, `recoverContinue` | one executor at a time (`alive`); the lease itself is assumed (A-lease) |
| `Exit(e, handoff)`, `Restart` | `Step.crash handoff`, the recoveries | |
| `Stop`, `EndTurn` | `Step.stop`, `Step.recoverFail` | |
| kind `Ask`, `Waiting`, `Deliver`, `Ack`, outbox | not ported | the code has no outbox: a request is an effectful call (answered `LOST` after an exit), a reply is derived from the turn's outcome and acknowledged by `Replied`. See the loop audit, #107 |
| `Kind` (constant per call) | `eff : Bool → Id → Effect` | in the code the class is the catalog's at recovery time and depends on the attachment (F1) |
| `NeedsWork` | `D.needsWork`, `D.needsWorkAt` | the fold agrees; the index that executors actually read does not list an owed reply (F3c) and is absent from the TLA+ model |

Invariants: `AtMostOnce` → `at_most_once_effectful`, `at_most_once_detached`;
`WriteAhead` → `write_ahead`; `HonestOk` → `honest_result`; `LostOnlyEffectful`
→ `lost_only_started_effectful`, `cut_off_only_detached`; `AcceptedOnce` →
`Inbox.accepted_once`; `AttemptsBounded` → `attempts_bounded` (and `CrashLoop`
for what the bound is worth); `TerminalStable` → `terminal_stable`;
`ParentNotStranded` → `fold_owed`; `LeaseLive`, `SentOnce` not ported.
`CallsAnswered` → `calls_answered`; `Settles`, `InputsAccepted`,
`RequestAnswered` not proved.

Where the TLA+ file is out of date or too coarse to see what the code does:

1. `Accept` and `Sample` carry `Progress`; the code has no `StepStarted` and
   input is not progress.
2. `Retry`/`Spawn` leave the journal alone; the code commits `CallsStarted`
   again, which resets the count (F2). With `MaxExits` bounded the liveness
   check cannot notice.
3. Effect kinds are constants; in the code they are read from the current
   catalog and attachment (F1).
4. Calls start and finish one by one; the code starts a group with one fact
   and commits its results together (F5).
5. The `Ask` call stays `started` across exits and is answered by the reply;
   in the code it is an effectful call answered `LOST`, and the reply arrives
   as inbox input. There is no outbox and no `Ack` guard on the recipient's
   durable inbox (#107).
6. `NeedsWork` is what executors act on; in the code they act on the working
   index, a separate derived structure with its own races (F3).
7. Background tasks and held requests are not modelled (the RFC says so).

## 6. Divergences, and which side should change

| | Where | Divergence | Change |
|---|---|---|---|
| D1 | `session-store/src/inbox.rs:12-15` vs `agent.rs:3170-3181` | the marker is written after `TurnStarted` (F3b) | code |
| D2 | `durable.rs:192-198`, `docs/specs/daemon.md` ("owed replies stay in their journals") vs `agent.rs:3097-3099` | an owed reply does not keep the journal listed (F3c) | code |
| D3 | RFC 0035 "Nothing that is unsafe to repeat runs twice"; `computers.md` "no fallback to the controller" vs `agent.rs:1150`, `computers/src/lib.rs:1453-1458` | F1 | code; and `computers.md` should say what a restart does to an attachment |
| D4 | RFC 0035 "idempotent: rerun with the call id as idempotency key"; TLA+ `keyed` | no key is passed: the call is simply run again (`durable.rs:220`; MCP `idempotentHint`, `crates/mcp/src/stdio.rs:339-351`) | spec: "run again; the tool declares that a repeat changes nothing more" |
| D5 | RFC 0035 facts `CallStarted(id)`, `CallFinished(id, result)`, `StepStarted`, `StepCompleted` | the code has `CallsStarted {ids}` per group and no finish fact; the result item is the finish, committed after the group | spec (the RFC's implementation section is right, its tables are not), or code for F5 |
| D6 | RFC 0035 Bounds, "progress facts are finite" | F2 | code; then the sentence is true |
| D7 | RFC 0035 Bounds: the note "bruh restarted at …; these calls were lost; these requests are still being worked on" | the note has no time and no requests (`agent.rs:240-269`) | spec |
| D8 | RFC 0035 storage: "SQLite backend: an `inbox` table, primary key `(session, id)`" | both backends use `<journal>.inbox/` files (`session-store/src/lib.rs:611-614`), as `session.md` says | spec (RFC) |
| D9 | RFC 0035 messaging: delivery into the recipient's durable inbox, then acknowledge; `Fact::Replied` doc (`durable.rs:55-56`) | replies and notes to the root are not kept (#107, loop audit) | code |
| D10 | `docs/specs/lifecycle.md`: `TaskStarted` "committed in the same batch as the result that names it"; settled "once nothing more can be asked of it" | the fact queue releases them into other batches (lifecycle audit G1, G2; F4) | code |
| D11 | `state.rs:202-203` ("The journal does not say which input asked for no answer") | a recovered turn asks the provider again where the live one rested (`Phase.silent_step_differs`) | spec should say so; a fact would remove it |
| D12 | TLA+ file | section 5, items 1 to 6 | update the model once F1 and F2 are decided |

Consistent with the code, by reading (no finding): `docs/specs/plugins.md`
"Journal authority" (one atomic batch for related items and facts; durable,
then installed, then handlers notified: `commit_records`, `agent.rs:3339-3364`;
an uncertain write stops the handle: `file_writer.rs:134-145`; batches are
flattened for replay); `docs/specs/session.md` on the torn tail;
`docs/specs/lifecycle.md` on suspending before anything is killed and on which
exits leave supervised commands running; the 24 hour and four-at-a-time rules
of `docs/specs/daemon.md` (`adopt.rs:22-26, 110-115`).

## 7. Assumptions

- **A-codec.** No newline inside an encoded record; a record decodes to
  itself; a proper prefix decodes as incomplete. Checked on 2491 prefixes of a
  real journal.
- **A-prefix.** A crash leaves a prefix of the bytes appended (`fdatasync`
  after every append, `file_writer.rs:141-142`).
- **A-lease.** At most one writer per journal: `flock`, taken before the
  journal is scanned or truncated (`file_writer.rs:37-41, 94-102`), released by
  the kernel when the process dies. Not modelled.
- **A-ids.** Tool-call ids are unique within a journal. The code tolerates
  reuse across turns (`state.rs:444-451`, `started` is per turn). A reused id
  inside a turn makes an unstarted call look started (answered lost: safe), and
  a reused id could meet a spool left by a crash between a result's commit and
  `spool::collect`.
- **A-eff.** The catalog reports for a call the effect class it had when it
  ran (`Stable eff`). False across an attachment: F1.
- **A-decl.** Tools declared read-only or idempotent are.
- **A-spool.** A local supervised command has its spool before it starts, and
  the spool is removed only after its result is journaled. Spool creation and
  start are one step in the model; in the code a crash between them leaves a
  spool with no pid, reported cut off (conservative). False when the spool
  cannot be created: F6.
- **A-compact.** A compaction never drops an unanswered call
  (`agent.rs:3400-3417`, `state.rs:277-287`).
- **A-batches.** (H-receipt) `TaskStarted` rides with the receipt; (H-report)
  `TaskNotified`/`TaskSettled` ride with the notice, the collect's result or
  the cancel's. Refuted in some executions by the lifecycle audit.
- **A-fresh.** The inbox is restored into an empty in-memory queue (F8
  otherwise).
- **A-paths.** A journal keeps its path: task facts name the journal that
  wrote them by path (`durable.rs:84-86`, `229-236`), so a journal that was
  moved takes none of its tasks back.
- **Fairness** (liveness only): F-exec, F-tool, F-proc, F-exit, F-restart of
  section 3.4.
- Not modelled: work a committed control asks for without input
  (`State::begin_work`, `agent.rs:1794-1797`): its provider request runs with
  no `TurnStarted` in the journal, which is written only if the response asks
  for calls (`agent.rs:3147`), so an exit during that request is not resumed
  and `terminal_stable` holds for input-started turns only. Also not modelled:
  several agents and their messages; the live task table's
  internals; plugin record handlers (their replay safety is the plugin's
  obligation, `docs/specs/plugins.md`); the SQLite catalog; forks; the one-shot
  frontends' choice of `resume` over `recover`.

## 8. Where this area touches the other audits

- **Loop** (`Bruh.Loop`, branch `audit/lean-loop`): takes `fold_owed`,
  `fold_held_owed` and the inbox theorems as its assumptions D1/D2. Its issues
  [#107](https://github.com/birdayz/bruh/issues/107) (replies and notes to the
  root never reach a durable inbox, yet `Replied` is recorded) and
  [#108](https://github.com/birdayz/bruh/issues/108) are where "at least once
  across a restart" fails; D9 and F3c above come from that exchange.
- **Lifecycle** (`Bruh.Lifecycle`): owns the task fact queue. Its G1 and G2 and
  this report's F4 are the executions in which `Tasks.lean`'s hypotheses do not
  hold.
- **Config** (`Bruh.Config`): recovery classifies and reruns calls through the
  catalog as it is at recovery (`agent.rs:1147-1150`, `1712-1717`), not the one
  the model step saw. An MCP tool whose server is not ready yet is unknown,
  hence effectful (`tool.rs:2229-2233`): safe for "may it run again", but an
  unstarted call of it is rerun and fails as an unknown tool. The daemon waits
  up to 30 s for MCP before its first adoption (`adopt.rs:219-236`); other
  executors do not. This is A-eff seen from the configuration side. A managed
  configuration generation is not journaled either, so a resumed turn runs
  under whatever the new process built.

## 9. Proposed spec changes

Draft text, for a new `docs/specs/durable-execution.md` ("Guarantees") unless
noted. Nothing in `docs/specs` was edited. Each guarantee names its theorem in
`proofs/Bruh/Durable/`.

### 9.1 The journal file (for `docs/specs/session.md`, "Journal format")

> **Crash consistency.** A journal is a header line followed by one line per
> committed batch. Whatever prefix of the appended bytes survives a crash,
> opening the journal succeeds (given a complete header), leaves exactly the
> first *k* committed lines on disk and replays exactly their records, in
> order: a batch is replayed whole or not at all, and nothing after a missing
> batch is kept. Opening again changes nothing.
> *Model:* the file as a byte string; `scan`/`reopen` of
> `session-store/src/journal.rs`. *Assumes:* an encoded record contains no
> newline, decodes to itself, and a proper prefix of it decodes as incomplete
> JSON; a crash leaves a prefix of what was appended.
> *Proved:* `Bruh.Durable.Journal.reopen_prefix`, `reopen_after_crash`,
> `reopen_idempotent`, `replay_whole_batches`.

### 9.2 The fold

> **The journal is the state.** An agent's execution state is
> `Durable::fold` of its journal and nothing else. Folding composes: the state
> after committing a batch is the fold of the journal with that batch appended,
> so a live executor and one that replays the journal later hold the same
> state. A turn is running exactly when the journal's last turn boundary is
> `TurnStarted`. A reply to request *id* is owed, to the agent that asked,
> exactly when the last `RequestAccepted`/`Replied` fact about *id* is
> `RequestAccepted`; a held request is an owed one. An input id is accepted
> exactly when some `InputAccepted` names it, and stays accepted.
> *Proved:* `Bruh.Durable.D.run_append`, `fold_working`, `fold_owed`,
> `fold_held_owed`, `fold_accepted`, `Reach.refines`.

### 9.3 Calls across exits

> **Write ahead.** A call whose tool was ever invoked is named by a
> `CallsStarted` fact committed before the invocation. A call no `CallsStarted`
> names never ran. *Proved:* `write_ahead`.
>
> **At most once.** Whatever executors exit, and wherever, the effect of an
> *effectful* call is started at most once, and a *supervised* (detached)
> command is started at most once: a later run of its call finds its spool and
> reattaches, reads the recorded exit, or reports it cut off. Read-only and
> idempotent calls may be run again.
> This holds wherever the agent is attached and however that changes: the two
> counts are of starts on the controller and on a computer together.
> *Assumes:* tool-call ids are unique in a journal; a supervised command's spool
> exists before the command starts; a call that can attach is a script
> (effectful, not a machine tool); a recovered turn runs its started calls
> before, and never in a group with, calls that had not started.
> *Proved:* `at_most_once_effectful`, `at_most_once_detached` (with the fix
> for #96; before it, see #96).
>
> **Honest results.** A call answered with its tool's own result was run. A
> call is answered "interrupted: may have partly run" only if `CallsStarted`
> names it and its tool is effectful, supervised or a machine tool; only a
> supervised command is answered "cut off"; only a machine tool is answered
> "its computer is not connected, this call did not run". An unanswered call
> that was started is in the fold's `started` set, so recovery never runs a
> started effectful call again.
> *Proved:* `honest_result`, `lost_only_when_unsafe`, `cut_off_only_detached`,
> `refused_only_routed`, `started_if_ran`.
>
> **Terminal is terminal.** A journal with no running turn starts working
> again only by accepting input, in the batch that carries `TurnStarted` (or,
> not modelled, when a committed control asks for work and the model answers
> with calls). Recovery never starts a turn. While no turn runs, no call is
> unanswered.
> *Proved:* `terminal_stable`, `complete_at_rest`.

### 9.4 Recovery

> **Recovery acts on the journal alone and is idempotent.** Nothing an
> executor held in memory survives its exit. If an executor recovers a journal
> and exits before anything else is written, the next recovery answers no
> further call, changes no answer, and runs the same calls again; only the
> attempt count moves. A replay that ends the turn leaves a journal another
> replay writes nothing to.
> *Proved:* `nothing_survives_exit`, `recover_twice`, `replay_ending_settles`.
>
> **The resume bound.** Progress is a model step, a tool result, a turn
> boundary, or the start of a call that had not started; accepting input and
> starting a call again are not. A step without progress leaves the attempt
> count alone, except an executor taking the journal, which adds one. So in any
> stretch of execution without progress the turn is recovered at most
> `MAX_ATTEMPTS` times, whatever the executor does in between, and the next
> executor that takes it ends it as failed.
> *Proved:* `attempts_bounded`, `no_progress_step`, `crash_loop_bounded`,
> `exhausted_recovery_fails` (with the fix for #97; before it, see #97).
>
> **A resumed turn waits for what the live one waited for.** After every
> accepted input, provider response and tool result, the phase derived from
> history on resume is the phase the live agent was in. Exceptions: a turn
> that rested after a silent response, or after a response of reasoning only,
> asks the provider once more; a stop check in progress is not repeated.
> *Proved:* `Bruh.Durable.Phase.recovered_eq_live`.

### 9.5 The durable inbox (for `docs/specs/session.md`, "Durable inbox and working index")

> **Accepted once, never lost.** An entry enters history at most once,
> however often it is restored. An entry that was put is accepted, was
> explicitly discarded, or is still in the store. While an executor has the
> journal open, its queue holds exactly the stored entries the journal has not
> accepted; a restart restores those and removes the accepted ones.
> *Model:* one journal's store, queue and `InputAccepted` set; restore into an
> empty queue; order not modelled.
> *Proved:* `Bruh.Durable.Inbox.accepted_once`, `never_lost`,
> `queue_is_unaccepted_store`.

The working index should get no guarantee text until F3 is fixed. Then:
"a journal that needs work (a running turn, an owed reply, an open task whose
notice is owed, queued input) is listed".

### 9.6 Background tasks (for `docs/specs/lifecycle.md`, "Background tasks across a restart")

> **Reported, never silently dropped.** A task the journal started is still
> open in it, or its end is in history: a completion notice naming it, the
> result of collecting it, or the model's cancel. Whoever has the journal open
> holds every task it has open, reattached or lost. A completion or a loss is
> announced at most once across any number of restarts. The spool of an open
> supervised task is there for a later executor.
> *Assumes:* `TaskStarted` is committed with the receipt, `TaskNotified` with
> the notice, `TaskSettled` with the notice of a loss, the collect's result or
> the cancel's.
> *Proved:* `Bruh.Durable.Tasks.task_never_dropped`, `open_task_is_held`,
> `told_once`, `spool_kept_while_open`.
> *The assumption is not established by the code today* (lifecycle audit).

### 9.7 Progress

> **Calls are answered.** While an executor lives, takes a step whenever one
> is enabled, invoked tools return and running supervised commands end, every
> unanswered call of the turn gets its result into the journal within a bounded
> number of steps; then the turn waits only for the provider, or ends. A
> journal without an executor can always be recovered.
> *Proved:* `internal_decreases`, `quiescent_complete`, `calls_answered`,
> `recovery_enabled`, `turn_can_end`.

### 9.8 Corrections to existing text

- RFC 0035, Recovery table, "idempotent": drop "with the call id as
  idempotency key" (D4).
- RFC 0035, fact table: replace `StepStarted`/`StepCompleted`/`CallStarted`/
  `CallFinished` by the facts that exist, and say results are committed once a
  group has returned (D5), unless F5 is fixed in code.
- RFC 0035, Bounds: the note's wording (D7). Storage: the SQLite inbox table
  does not exist (D8).
- `docs/specs/computers.md`, Attachment: say what a restart means for an
  attached agent, once F1 is decided.

### 9.9 Where calls run (for `docs/specs/computers.md`, "Attachment", and `docs/specs/lifecycle.md`)

> **A resumed agent is where the journal says.** The journal records the
> agent's target (`Attached`), in the first batch committed after its routed
> tools report another one. Whoever opens the journal restores it: until the
> agent attaches or detaches by itself, its target is the one the journal last
> recorded, and if that is a computer it is not connected.
> *Proved:* `resumed_target`.
>
> **A resumed attached agent starts nothing on the controller**, and nothing
> on the computer either until it attaches it again: calls that had not started
> are refused ("did not run"), started ones are answered "may have partly
> run". A machine tool starts on the controller only when the agent's target is
> `local`; a start on a computer is always a first start, by an agent that
> attached the computer in this process.
> *Proved:* `resumed_attached_starts_nothing_here`, `controller_start_is_local`,
> `remote_start_is_first`, `remote_at_most_once`.
>
> **Never on both.** A call that was started on a computer is started on the
> controller only if the agent's target was changed while that call was in
> flight; an effectful or supervised one not even then.
> *Proved:* `never_both_unless_moved`, `at_most_once_effectful`,
> `at_most_once_detached`.

## 10. After the fixes for #96 and #97

`fix-96-97` sent the final design; the Lean tree on branch
`audit/audit-durable-fixed` models it. The fix itself was not merged when this was written, so the new
definitions cite functions, not lines.

### 10.1 The design as modelled

- **`Fact::Attached { computer }`** (`"local"` after a detach), fold field
  `Durable::computer`; it outlives turns. `commit_state` adds it to the first
  batch after the agent's routed tools report another target than the journal
  last recorded (`targetFact`, `St.commitT`). Recovery's own batches do not
  carry it.
- **Restore.** Every replay (`recover` and plain `resume`) restores the
  attachment as *attached, not connected* (`Vol.restored`).
- **Classification.** `Recover::of(started, effect, spooled)` with the effect
  class on the restored target (`effOf`, `lostNow`): a started effectful call is
  lost; a machine tool on a computer is effectful; a started supervised command
  is run again only if its spool exists, else lost. Calls that had not started
  are run again; the router refuses a machine tool whose computer is not
  connected (`Step.refuse`, result kind `refused`: "did not run").
- **Later calls** of the resumed agent are refused the same way until it
  attaches or detaches (`Step.attach`, which needs a running script).
- **#97.** `CallsStarted` resets the attempt count only if it names a call not
  already started (`D.apply`).

Two things the model takes from the code as it is, and that the proofs need:
a call that can attach is a script (`Tools.WF`); and a recovered turn runs the
calls that had started before, and never in a group with, calls that had not
(`hmix` of `Step.startGroup`: `drive_inner` runs the open calls first in
history order, and `batches` cannot join what is left of the group in flight
with the call after it, which is exclusive or follows an exclusive call).

### 10.2 What is proved now

The invariant has 46 parts and holds with **no assumption about the catalog**
(`Step.inv`, `Reach.inv`); `Stable eff` is gone.

| Before | Now |
|---|---|
| `at_most_once_effectful`, `at_most_once_detached` under A-eff | the same theorems, unconditional: at most one start, controller and computer together, wherever and however the attachment changes |
| `ran_there_then_here` (counterexample, F1) | `resumed_attached_starts_nothing_here`, `controller_start_is_local`, `remote_start_is_first`, `remote_at_most_once`, `never_both_unless_moved`, `resumed_target` |
| `rerun_crash_loop_unbounded` (counterexample, F2); `provider_crash_loop_bounded` for one kind of loop | `no_progress_step`, `crash_loop_bounded`, `exhausted_recovery_fails`: the bound for every stretch without progress, reruns included |
| `lost_only_started_effectful` | `lost_only_when_unsafe`, `refused_only_routed` |
| `recover_twice` | the same, with the spool test (no spool appeared or went in between) |
| `calls_answered` and the rest of `Liveness` | the same, with the refusal and the remote start among the internal steps |

### 10.3 What the model says about the design

Passed on to `fix-96-97`:

1. **The design is sound in the model.** In particular the spool rule
   ("a started supervised command is run again only if its spool exists") is
   what keeps `bash` at most once when the journal has not yet recorded an
   attach: the attaching script and a `bash` call can share a group, the `bash`
   then runs on the computer under a journal that still says `local`, and after
   an exit it has no spool and is answered lost.
2. **Residual, low.** The `Attached` fact is committed with the *next* batch,
   not before the new target is used. A machine tool that is neither effectful
   nor supervised and is in flight when the target changes can therefore be run
   again on the journal's (old) target after an exit. Only `write` (idempotent)
   and `read` (read-only, no effect) are such tools, and `write` is exclusive,
   so the change has to come from a background script that attaches while a
   `write` is in flight. `never_both_unless_moved` is the exact statement. To
   close it, journal `Attached` before the target is used (write ahead), or
   have a routed tool refuse to run on a target the journal does not record yet.
3. **Reliance on grouping.** Reattaching, rather than starting on a computer, a
   call that had started here relies on no script attaching while it is rerun,
   which holds because started and unstarted calls never share a group. A
   regression test for that property of `batches` on a recovered list would pin
   it; so would making `Routed::run` reattach whenever the call's spool exists.
4. **Precision.** A local `bash` whose `CallsStarted` was committed and whose
   spool was not yet created at the exit is now answered lost, where before it
   was run ("no spool proves never started"). Safe. The RFC's recovery row for
   a started detached call should drop "spawn it if it never started".

`fix-96-97` answered (not checked against a PR yet; none is open):

- Points 1, 2 and 4 are taken into the RFC text of the fix: the spool rule as
  load-bearing, the residual of point 2 stated, "spawn it if it never started"
  removed for started detached calls.
- Point 3: no test pins it. Their argument: groups run one after another, so
  what is open at an exit is the rest of the last started group `G` and the
  unstarted calls after it; `G` ended because it is one exclusive call or
  because the next call is exclusive, and either way an exclusive call stands
  between the started and the unstarted ones in the list recovery batches
  again. The argument needs one more premise, which the model also takes: a
  tool has the same scheduling class (parallel or exclusive) when the list is
  batched at recovery as when the step was batched.
- The two assumptions of the model are confirmed: `compute.attach` on a
  restored agent connects afresh and is from then on the agent's own choice
  (attach and detach happen only inside a script call, or by a pin at spawn);
  and `Attached` is committed in the first `commit_state` batch, of any kind,
  after the attached computer differs from the last one journaled.

**Review of the fix, PR #123 at `c21d9fe7`** (by reading; sent to `fix-96-97`).
The code matches the model of section 10.1 in every transition but one:

- *The spool test misses background commands.* `replay_continuing` tests
  `<journal>.calls/<dir_name(id)>` only (`crates/core/src/agent.rs:1182-1186`
  in the PR). A `bash` call with `background: true` keeps its state in
  `<dir_name(id)>.task` (`tools/bash.rs:476-480`, `spool.rs:118-119`), so a
  started background command whose receipt is not journaled yet is now
  answered lost, where before it was run again and reattached. `TaskStarted`
  rides with the receipt, so nothing takes the command back: after a daemon
  hand-off it runs on with no owner and no notice, and its spool is never
  collected. With F5 the window is as long as the slowest call of the group.
  Safe, but it breaks `lost_only_when_unsafe`. Fix: test both names
  (`spool::task_spools`), which is the model's `spooled`.
- Open question: a live agent connected to a computer that replays a journal
  which says `local` stays attached (`restore_attachment` acts only when the
  journal names a computer). No path found that does this.

### 10.4 Still open

- **TLA+.** `DurableExecution.tla` is not updated yet. The changes are the ones
  of section 5 plus this design: an `Attached` fact and a volatile attachment,
  a refused result, the spool test in `Spawn`, `Retry` writing `CallsStarted`
  with the new progress rule, no `Progress` in `Accept`, no `Sample`. TLC is not
  installed on this machine (no Java), so the four configurations and the
  mutation table of the RFC have to be re-run wherever it is.
- **Line numbers** for the new code, once the fix is merged.
- F3 (#98) and F4 to F8 (#114) are unaffected by these fixes.
