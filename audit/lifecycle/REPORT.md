# Lifecycle and cancellation: audit report

Part of the correctness initiative ([#95](https://github.com/birdayz/bruh/issues/95)).
Audited at `05f323f7` (origin/main). Advisory: no code or spec of bruh was changed.

- Lean 4 proofs: `proofs/Bruh/Lifecycle.lean` and `proofs/Bruh/Lifecycle/*.lean`
  (namespace `Bruh.Lifecycle`, 4,900 lines, toolchain `leanprover/lean4:v4.37.1`,
  no Mathlib, no dependencies). The scaffolding (`proofs/lakefile.toml`,
  `proofs/lean-toolchain`) is byte-identical to the other auditors', so the
  four areas merge without conflicts.
- Check everything: `audit/lifecycle/check.sh` builds the proofs, fails on any
  `sorry`, fails on any definition that does not cite the code it models, and
  prints the axioms of the 70 headline theorems (only `propext`,
  `Classical.choice`, `Quot.sound`). About 75 s cold, seconds warm.
- Reproductions of every refuted property the code can show:
  `audit/lifecycle/repro/` (`run.sh` applies them to a throwaway worktree).

## Since the audit

This report is of `05f323f7` and is not kept up to date: the issues are. One
finding came later and belongs to F1.

- **F1 is fixed for direct calls** by #122 (#101): the worker of handed-off
  work gives its foreground permit back. The model on main follows with PR
  #146.
- **F1b, [#129](https://github.com/birdayz/bruh/issues/129) (medium-high,
  reproduced on main at `e4522e4a`).** The fix does not reach the commands
  that scripts await. Such a command is a nested foreground call
  (`crates/core/src/execution.rs:1523-1538`: `spawn_foreground`, then
  `wait_result`, never a handoff). Its script holds no permit; handed off, or
  started in the background, it is a background task, and the command keeps a
  foreground permit for as long as it runs. Eight such commands and every
  later foreground call of that agent queues: a nested one for ever, a direct
  one until its own handoff moves it to the background pool. In script mode
  every `bash` is nested. Reproduction: `repro/task_reattach_f1b.rs`,
  `repro/run-main.sh`; output in `repro/README.md`.

## 1. At a glance

### Findings

| id | severity | what | status | issue |
|---|---|---|---|---|
| F1 | medium-high (liveness) | Foreground work handed to the background after the 120 s wait keeps its *foreground* execution permit. Eight never-ending commands and no foreground operation of that agent starts again. | refuted in Lean, reproduced | [#101](https://github.com/birdayz/bruh/issues/101) |
| G1 | medium | A background task started by a *background* script is never journaled. After a restart it is forgotten, not reported lost. | refuted in Lean, reproduced | [#102](https://github.com/birdayz/bruh/issues/102) |
| G2 | medium-low | `TaskSettled` can be journaled before the task's `TaskStarted`; the fold keeps the task open for ever and a restart announces a cancelled task as lost. | refuted in Lean, reproduced | [#103](https://github.com/birdayz/bruh/issues/103) |
| G3 | medium-low | A collected task is settled and its spool removed by a batch that does not hold the collecting call's result: a crash between two commits loses a finished command's output. (Found by audit-durable; modelled and reproduced here.) | refuted in Lean, reproduced | [#114](https://github.com/birdayz/bruh/issues/114) |
| W1 | medium-low | The daemon closes its conversations one after another, not concurrently as lifecycle.md says. Eight busy conversations exceed the 15 s watchdog: exit 1, no grace for the rest. | refuted in Lean, reproduced with the real binary | [#109](https://github.com/birdayz/bruh/issues/109) |
| D1 | low-medium | After `agents delete` returned, the deleted agent's turn is still polled while its processes get their grace: it takes another model step and runs another tool (it wrote a file). | refuted in Lean, reproduced | [#117](https://github.com/birdayz/bruh/issues/117) |
| H1 | low (latent) | A completion marker drained while its task is observed is discarded and never re-queued. No code path does that today. | refuted in Lean (unreachable in the code) | [#117](https://github.com/birdayz/bruh/issues/117) |

Notes without a failing property (§ 2.8): N1 the one-shot's two-step close;
N2 processes started inside `Tool::run` are in the root scope only
(reproduced; [#117](https://github.com/birdayz/bruh/issues/117));
N3 MCP stdio groups are outside `process::Scope` (noted on [#100](https://github.com/birdayz/bruh/issues/100));
N4 a queued handoff says "still running" ([#117](https://github.com/birdayz/bruh/issues/117));
N5 `SessionAgent::close` has no deadline around its resources (noted on
[#109](https://github.com/birdayz/bruh/issues/109)); N6 scripts can wait on each other through `tasks.collect`; N7
uncollected results pin a conversation.

### The six properties asked for

| property | verdict | theorems (all in `Bruh.Lifecycle`) |
|---|---|---|
| P1 every owned operation has exactly one owner | **proved** | `Tasks.open_task_is_supervised`, `Tasks.no_orphan_future`, `Tasks.terminal_is_final`, `Tree.tree_is_closed`, `Handoffs.value_has_one_fate` |
| P2 teardown terminates within the hard bound and resolves every pending wait | **proved** for the bound and for task waits; **refuted** for the daemon's "one grace" (W1); liveness of worker drop under an explicit fairness assumption | `Deadline.tasks_shutdown_bound`, `retire_bound`, `agents_suspend_bound`, `frontend_exit_bound`, `watchdog_bounds_exit`, `Process.GraceLoop.grace_loop_bound`, `Tasks.wait_resolves_after_close`, `Tasks.workers_settle_after_close`; refuted: `Deadline.sequential_close_exceeds_watchdog` |
| P3 cancellation propagates to all descendants | **proved** for the table, the scope and the tree; **refuted** for "a deleted agent stops acting when delete returns" (D1) | `Tasks.close_cancels_everything`, `Process.no_group_outlives_teardown`, `Tree.delete_removes_subtree`, `Tree.dead_creator_cannot_install`, `Handoffs.hold_released_or_dropped`; refuted: `Retire.code_deleted_agent_acts` |
| P4 nested admission cannot deadlock or exceed bounds | **proved** for bounds and for deadlock on permits and admissions; **refuted** as freedom from starvation (F1) | `Tasks.slots_bounded`, `Tasks.coordinator_holds_no_permit`, `Script.Submitter.in_flight_bounded`, `Script.Admission.interpreters_bounded`, `Script.no_resource_deadlock`; refuted: `Tasks.foreground_starvation` |
| P5 a background task is collected, reported lost, or cancelled, never leaked | **proved** for the live table; **refuted** across a restart (G1, G2, G3) | `Tasks.background_task_accounted`, `Tasks.result_delivered_once`, `Tasks.one_notice`, `Tasks.notice_is_owed`; refuted: `TaskFacts.code_start_never_journaled`, `code_settled_before_started`, `code_spool_removed_before_result` |
| P6 closing a terminal never kills work it should leave running and never leaves zombies | **proved** for an attached terminal and for `process::Group`s; limits in § 6 | `Daemon.detach_leaves_work_running`, `Daemon.reap_only_at_rest`, `Daemon.watched_is_never_reaped`, `Daemon.reaped_stays_at_rest`, `Process.hard_kill_reaches_every_owned_group`, `Process.closed_scope_kills_on_adoption`, `Process.suspended_detached_is_left_alone` |

## 2. Findings

Each finding gives the property, the counterexample trace, where the code does
it, the reproduction, and the smallest fix.

### F1. Handed-off foreground work keeps its foreground permit (medium-high)

**Property refuted.** "Each agent gives foreground work (`slots`) and
background work (`background_slots`) separate pools of this size so
long-running background services cannot starve foreground calls"
(`crates/core/src/task.rs:28-31`); scheduling.md § Work admission:
"owned background work cannot exclude later tool calls merely because it is
still running".

**Trace** (`Tasks.starvationTrace`, Lean; one action per critical section):

1. Eight times: `spawn .fg hidden` (a direct `bash` call without `timeout_ms`:
   `spawn_foreground`, task.rs:923-939, takes from `Tasks::slots`), `install`,
   `start` (the worker takes a foreground permit, task.rs:1061-1064), then
   after `FOREGROUND_WAIT` = 120 s (`crates/core/src/tool.rs:1133`) the call's
   timer fires and `promote` makes it a background task
   (`crates/core/src/scheduling.rs:107-117`). `promote` (task.rs:1365-1409)
   only changes visibility: the worker keeps `_slot`.
2. State: eight *visible, running* tasks, `used .fg = 8`
   (`Tasks.handed_off_work_keeps_its_foreground_permit`).
3. A ninth foreground operation is admitted and its `start` is a no-op: no
   permit. It stays `queued` in every continuation in which none of the eight
   ends (`Tasks.foreground_starvation`: for all `more` with no `finish`,
   `push` or `dropWorker` of tasks 0..7).

What the model sees then: a direct call waits its whole 120 s and returns a
receipt with `status: "queued"` and the reason "still running after 120s, so
it was moved to the background rather than stopped"
(`scheduling.rs:128-145` writes that text whatever the state: note N4), then
waits for a completion notice that cannot come. A call nested in a script
never yields (`crates/core/src/execution.rs:1491-1499`, 1523-1538), so the
script waits until its 24 h wall deadline. In script mode, the product
default, every `bash` is nested: eight scripts each awaiting a server or a
`tail -f` wedge the agent's shell for good. `tasks cancel` still works (it
needs no permit), which is the way out.

**Reproduction.** `repro/scheduling_tests_f1.rs`, through the real
`Batch::resolve`: the ninth call returns `{"status":"queued", "reason":"still
running after 0s, so it was moved to the background …"}` without having run; a
tenth, non-yielding call never finishes; the control with the same eight
commands as explicit background work returns `hi`
(`Tasks.explicit_background_leaves_foreground_free`).

**Fix (minimal).** At promotion of work admitted to the foreground pool, give
the foreground permit back: keep the permit in the entry rather than in the
worker's frame so `promote` can drop it, and take a background permit only if
one is free (never wait: scheduling.md forbids queueing running work behind
another semaphore). Work that is still queued when it is handed off should
wait on the background pool instead. Then "a visible task holds no foreground
permit" is an invariant and `foreground_starvation` becomes unprovable.

### G1. A background script's background tasks are never journaled (medium)

**Property refuted.** lifecycle.md § Background tasks across a restart:
"the task itself is recorded in its agent's journal … Every other task (a
background `script`, a command a script started, any other tool) … is
re-registered as failed and *lost*: its completion notice names it"; and the
code's own comment at `execution.rs:1508-1509`.

**Trace** (`TaskFacts.code_start_never_journaled`).

1. `commit [1]`: a background script, call `1`, gets its receipt committed in
   the batch of its own call (immediately for `background: true`; at the 120 s
   handoff otherwise).
2. `promote (some 1)`: later the script starts a background task of its own
   (`bash.bg`). The nested call records `receipt_call` = the script's call
   (`execution.rs:1510-1518` → `spawn_in`, task.rs:764-786), and `promote`
   queues `TaskStarted` under that key (task.rs:1399-1400).
3. `take_facts` releases a keyed `TaskStarted` only in a batch whose results
   contain that call (task.rs:908-919; `commit_state`, `agent.rs:3150-3157`).
   Call `1`'s result was committed in step 1 and is committed once. For every
   continuation without it, the fact stays in `Inner::started` and is never in
   the journal.

**Reproduction.** `audit_g1_…` in `repro/task_reattach_g1_g2_g3_n2.rs`: after
two more turns the journal holds `TaskStarted` for the script only; after
`recover` the nested task's handle resolves to "belongs to a different or
expired task owner … did not record its tasks". The receipt had said "You will
receive a user message when this task finishes".

**Fix (minimal).** In `promote`, wait for no call when the receipt's call is
already committed (remember committed call ids while their tasks are open).
`TaskFacts.applyFixed` does this; `fixed_start_is_released` proves the fact
then leaves with the next batch.

### G2. `TaskSettled` before `TaskStarted` (medium-low)

**Property refuted.** The fold of `Durable::apply`
(`crates/core/src/durable.rs:165-181`) is only right if a task's `TaskStarted`
precedes its `TaskNotified`/`TaskSettled`. audit-durable carries that as the
explicit hypothesis H-task-order.

**Trace** (`TaskFacts.code_settled_before_started`): one response with calls
`1` (anything) and `2` (a script). The script starts a background task
(`promote (some 2)`) and cancels or collects it before returning (`settle`:
`TaskSettled` goes to `Inner::facts`, task.rs:266-281). `run_calls` commits
results in call order (`agent.rs:2166-2223`): `commit [1]` takes *all* of
`Inner::facts` (task.rs:914), so the batch of call 1 journals `TaskSettled`;
`commit [2]` then journals `TaskStarted`. Journal: `[settled, started]`; the
fold says open (`code_settled_before_started_folds_open`). Any commit in the
middle of a script does the same without a parallel call (a native plugin-fact
settlement such as `skills.load`).

**Reproduction.** `audit_g2_…`: journal order `ToolResult(f1), TaskSettled,
ToolResult(s2), TaskStarted(hang)`; `needs_work_at` = true (the journal stays
in the working index, a daemon adopts it); after a restart the cancelled task
is `Failed` and the model is told, in a new turn, that it "was lost in a
restart of bruh … It may have partly run".

**Fix (minimal).** Release a task's `TaskNotified`/`TaskSettled` only once its
`TaskStarted` has been released, in the same batch or an earlier one
(`TaskFacts.applyFixed`; `fixed_started_first`).

### G3. Settled and spool removed before the collecting result is journaled (medium-low)

**Property refuted.** lifecycle.md: "The spool of a settled task is removed
only after `TaskSettled` is journaled … so a spool that is gone always means a
task that is settled or never started". True, and not enough: the settling
collect's *result* is what carries the output.

**Trace** (`TaskFacts.code_spool_removed_before_result`): `TaskStarted` is
journaled; one response with calls `4` and `5`, where `5` is `tasks collect`
of the task (`settle (some 5)`). `commit [4]` journals `TaskSettled` and
removes the spool (`agent.rs:3173-3180`); the output exists only in the result
of call `5`, not yet committed.

**Reproduction.** `audit_g3_…`: `TaskSettled` is in the batch of the
unrelated call; the spool exists when that batch is written and is gone when
the collect's batch is written; with the journal cut between the two, the
recovered agent says the task "was not kept" and answers the collect call
"(interrupted: bruh restarted while this call was running …)". The output of a
command that had finished is unrecoverable.

**Fix (minimal).** Key a `TaskSettled` produced by a collecting call, and the
spool removal, on the batch that commits that call's result
(`TaskFacts.applyFixed`; `fixed_spool_after_result`).

### W1. The daemon closes its conversations one after another (medium-low)

**Property refuted.** lifecycle.md § Signals: "`web` and `daemon` … every
session closes gracefully (concurrently, so the bound is one grace, not one
per session)".

**Where.** `Hub::end_all` (`crates/web/src/conversation.rs:4271-4289`):
`for conversation in all { conversation.suspend().await }`. Each
`Conversation::close_as` ends its agents, then its root loop, then
`SessionAgent::close` (`crates/web/src/runtime.rs:29-44`), whose
`Tasks::shutdown` gives the root's process groups their grace.

**Trace** (`Deadline.end_all_is_sequential`,
`sequential_close_exceeds_watchdog`): `k` conversations cost up to `k` times
one conversation's bound; with eight that each hold one process surviving
`SIGTERM`, there is an execution of 8 × 2.02 s = 16.16 s, past the 15 s
watchdog (`crates/cli/src/lifecycle.rs:175-191`). The specified concurrent
close is 2.02 s.

**Reproduction** (`repro/audit_w1.rs`, real `bruh daemon`, mock provider,
script mode, `SIGTERM`; three runs): 1 conversation 5.1 to 5.4 s, exit 0;
3 conversations 6.3 to 7.0 s, exit 0; 8 conversations 15.1 to 15.2 s,
**exit 1**, stderr `bruh: teardown took over 15s; exiting`. About 2 s per
conversation on a 5 s floor (the service drain
that runs beside it, `crates/web/src/lib.rs:555`). The command in each
conversation is one a script started, so it has a temporary spool and is an
ordinary group: `suspend_detached` does not exempt it. In script mode every
running command is such a group.

**Cost of the watchdog path.** Exit status 1 instead of 0; conversations the
loop has not reached keep *running* their turns for up to 15 s after the
signal, then are cut by `kill_all` and `process::exit`: their ordinary groups
get `SIGKILL` with no `SIGTERM`, and between `kill_all` and `exit`
(`lifecycle.rs:180-186`) a killed call's result can still be journaled, which
is what "suspend before anything is killed" exists to prevent. Journals remain
adoptable and detached commands survive, so nothing is lost for good.

**Fix (minimal).** Join the closes (`join_all`/`JoinSet` over
`conversation.suspend()`), as the spec says. Better: mark every conversation
suspended before any grace starts, so no turn runs during another
conversation's grace.

### D1. A deleted agent keeps acting during its grace (low-medium)

**Property refuted.** P3, in the form a caller relies on: once `agents delete`
has returned, the deleted agent does nothing more. lifecycle.md states the
principle for signals ("The turn is not polled while its processes are
signalled: a killed tool would return and the turn would take another model
step after the human asked to stop") but `retire` does the opposite on
purpose (`crates/agents/src/lib.rs:476-505`: "while those operations (and the
turns that started them) still run to reap them").

**Trace** (`Retire.code_deleted_agent_acts`): `delete` (the slot leaves the
table; the caller has its answer) → `signal` (`retire`:
`scope.terminate(grace)`, lib.rs:485-490) → `step` (the signalled call
returns to the still-polled turn: its result is journaled, the model is asked
again, a tool runs). Only then `abort` (lib.rs:491-496).

**Reproduction.** `repro/agents_lifecycle_d1.rs`: the worker runs a
foreground `bash` and a background command that ignores `SIGTERM` (so the
grace stays open; the test waits until that command says its trap is set).
`delete` returns in 25 to 60 ms with the worker gone from the table and no
file; the killed foreground command is gone at the same moment; the file
`written by an agent that had been deleted` appears 0.23 to 1.1 s after the
delete (five runs, all showing it); the `SIGTERM`-ignoring command gets its
`SIGKILL` at the end of the grace, 2.0 s after the delete. Without a process
holding the grace open the window is one 20 ms poll and the step does not fit:
in one run on a loaded machine the `SIGTERM` arrived before the command had
set its trap, the grace ended at once, and no file was written.

**Scope.** The same order is in `Agents::shutdown` and in the web
`Conversation::close` for the root's turn (`conversation.rs:3544-3547,
3580-3586`). `Agents::shutdown_observed` (the session switch with a
countdown) already stops the turns first (`slot.stop.notify_one()`,
lib.rs:874-876), and `Agents::suspend` parks them first.

**Fix (minimal).** In `retire`, stop each slot's turn before terminating its
scope, as `shutdown_observed` does (`Retire.fixed_deleted_agent_is_silent`).
The driver then interrupts and parks in `retired()`, keeping the agent alive
for the grace. Cost: the turn's attached foreground calls are dropped hard, as
by any stop; background tasks keep their grace. If foreground commands of a
deleted agent must keep their `SIGTERM`, hold the turn future unpolled instead
of dropping it (pin it outside the `select!`).

### H1. A marker drained while its task is observed is lost (low, latent)

**Property.** `Tasks.notice_is_owed`: a background task that ended with an
uncollected result and an undelivered notice has a `TaskFinished` marker
queued or about to be pushed. Proved under the hypothesis `Disciplined`: no
marker is drained while its task is observed.

**Counterexample without it** (`Tasks.notice_lost_when_drained_observed`):
`spawn .bg`, `install`, `start`, `observe`, `finish`, `push`,
`drainObserved`, `unobserve`. The drain finds the task not eligible because it
is observed (`Tasks::eligible`, task.rs:1431-1433) and discards the marker
(`agent.rs:2923-2928`); dropping the observation only wakes
(`Observation::drop`, task.rs:518-528). End state: ready, unnotified,
unobserved, no marker, no worker.

**Why it is unreachable today.** `accept_inbox` runs only between model steps
(`agent.rs:1789`), after every call of the previous response settled
(`run_calls`, `agent.rs:2083-2164`); an `Observation` exists only inside such
a call (`scheduling.rs:95`) or on a hidden nested task (`execution.rs:1534`).
The existing test `active_observers_suppress_markers_and_last_drop_wakes_inbox`
(task.rs:2306-2324) calls `take_notification` directly and so never loses the
marker.

**Fix (minimal).** In `accept_inbox`, put a marker back when the only reason
it is not eligible is `observers > 0`; or have `Observation::drop` push a
marker for a ready, unnotified task when the last observer goes.

### 2.8 Notes

- **N1, the one-shot's two-step close.** `Tasks::interrupt_and_shutdown`
  (task.rs:1597-1601) sets `closed` first and cancels only after the `SIGINT`
  grace. In between an entry can be `queued` with its worker gone and its
  `JoinHandle` (and worker guard) still held: `Tasks.interrupt_window`. The
  second step resolves it. Harmless as called (`crates/cli/src/lib.rs:2001-2006`
  never drops the future half-way); if it were dropped, waiters on that entry
  and `settled()` would hang.
- **N2, processes started inside `Tool::run` (reproduced).** The admission step runs the
  tool on a spawned task that carries the journal and the handoffs but not the
  process scope (`execution.rs:915-1002`; compare `admit_process`, 1250, which
  enters it). A process the tool starts before returning (elevated `bash`,
  `crates/core/src/tools/bash.rs:735-737`; desktop and phone helpers) is
  adopted into the root scope only. Its guard still kills it when the call is
  dropped, and a host exit still reaches it; a session-scoped graceful stop
  (`agents delete`, a conversation's close) does not signal it and does not
  count it. lifecycle.md says such code "captures the scope first".
  `audit_n2_…` shows it: started inside `run`, in the root scope and not in
  the agent's; started by the deferred work, in both. Filed in [#117](https://github.com/birdayz/bruh/issues/117).
- **N3, MCP stdio servers.** They lead their own groups with their own
  `SIGTERM`/2 s/`SIGKILL` (`crates/mcp/src/stdio.rs:666-731`) and are not
  `process::Group`s: `kill_all` (the watchdog, the second signal, the final
  sweep at `crates/cli/src/lib.rs:1272`) and the crash reaper do not reach
  them; they rely on stdin end-of-file. lifecycle.md admits this for the
  reaper only. audit-config found that their `terminate` waits on the leader,
  not the group ([#100](https://github.com/birdayz/bruh/issues/100)); adopting
  them with `Group::adopt` fixes both. The missing sweep is noted on the same
  issue.
- **N4, the handoff receipt's wording.** `moved_to_background`
  (`scheduling.rs:128-145`) says "still running after Ns" for a call that is
  `queued` and never ran. Filed in [#117](https://github.com/birdayz/bruh/issues/117).
- **N5, no deadline around a session's resources.** `SessionAgent::close`
  awaits `resources.close()` unbounded (`crates/web/src/runtime.rs:41-43`),
  and `Conversation::close_as` awaits the root task unbounded
  (`conversation.rs:3588-3591`). audit-config showed `Runtime::close` waits
  for every lease; a lease held by an operation future is dropped only when
  the runtime drops the aborted worker (`Tasks.workers_settle_after_close`,
  under fairness), and `Tasks::shutdown` stops waiting for that after one
  grace. Outside a host shutdown nothing bounds a conversation's close, and
  the idle reaper closes sequentially (`conversation.rs:4256-4258`). What the
  unbounded await covers, in order (`crates/cli/src/daemon.rs:1219-1233`):
  compute ports and mounts, the computer runtime, every MCP close job
  (`crates/mcp/src/lib.rs:935`), every lease of every configuration
  generation (`crates/config/src/runtime.rs:462-467`; a script holds its
  `Lease<script::Limits>` for the whole execution,
  `crates/script/src/lib.rs:294-297`), and the two diagnostics tasks. Noted
  on [#109](https://github.com/birdayz/bruh/issues/109).
- **N6, scripts waiting on each other.** `Script.no_resource_deadlock` covers
  permits and admissions. A script may still `tasks.collect` itself or another
  script that collects it (handles are `<uuid>:<n>` with consecutive `n`):
  both wait until cancelled or until the 24 h wall deadline. No runtime
  resource is involved and `tasks cancel` ends it.
- **N7, results that pin a conversation.** A background task's result is kept
  until collected and `Activity::has_work` counts it (task.rs:399-408), so a
  conversation whose model ignored a completion notice is never reclaimed as
  idle; collected results are kept too (for a repeated collect), without
  bound over a session's life. Consistent with scheduling.md ("uncollected
  results remain owned"); worth knowing for a long-lived daemon.

## 3. The properties, one by one

Method: each component is a total step function `apply : State → Act → State`
where one action is one critical section of the code (one lock, or one atomic
read or write). A reachable state is `run apply init acts` for any finite list
of actions: the adversary is every interleaving of every thread, tokio task,
model request and of the runtime dropping aborted futures. Invariants are
proved by induction over `run` (`Basic.invariant_run`). Liveness is proved
from a measure that never grows and a fairness assumption stated in the
theorem (`Basic.eventually_zero`).

### P1. Every owned operation has exactly one owner: proved

Model: `Tasks` (`crates/core/src/task.rs`), with the worker future of
`spawn_owned` kept apart from the table entry.

- `tasks_owned` (invariant `Own`), and from it:
  - `open_task_is_supervised`: while the table is not closed, an open task has
    a live worker that was not aborted and a handle that is installed or about
    to be by the admitting `spawn_owned` (task.rs:1134-1143).
  - `no_orphan_future`: a worker running a tool's future has an entry in state
    `running`, or was aborted, or will be at its handle's installation. This
    covers the race the code comments on ("Cancellation can win before the
    handle is installed"), the entry removed under a running worker
    (`cancel_attached`, task.rs:1510-1516), and `close_inner` racing admission.
- `terminal_is_final`: once finished, failed or cancelled, no action changes a
  task's state. One outcome per operation.
- The handoff of foreground work to the background is inside this: the call
  disarms its guard and promotes with no await between
  (`scheduling.rs:114-116`), and the model lets `cancelAttached` and `promote`
  come in either order. Whichever is first, the work has one owner after it:
  the table as a background task, or nobody because it was cancelled and its
  hidden entry removed.
- `dropping_an_observer_cancels_nothing`, `collecting_open_work_changes_nothing`:
  observing is not owning. An observation that ends, and a collect that finds
  the work still open, change nothing about it.
- Process groups: `Process.no_group_outlives_teardown` (below) is the ownership
  statement for `Group` and `Scope`.
- Agents: `Tree.tree_is_closed`: every live agent's parent is the root or a
  live agent, in every interleaving of creations (two critical sections around
  an await), deletions, closes and session switches.
- Values a script awaits: `Handoffs.value_has_one_fate`: taken by the
  execution, dropped with the table, or given back to its producer, exactly
  once (the claim of `handoffs.rs:7-11`).

### P2. Teardown terminates within the hard bound and resolves every wait

**Bounds: proved.** `Deadline` transcribes the await structure of each stop
into a term and proves `bound_sound`: no execution exceeds the calculated
bound, whatever processes, tools, providers and MCP servers do.

| path | code | bound | theorem |
|---|---|---|---|
| `Scope::terminate` | process.rs:321-328, 495-513 | GRACE + POLL = 2.02 s, at most grace/POLL + 2 polls | `Process.GraceLoop.grace_loop_bound` |
| `Tasks::shutdown`, `interrupt_and_shutdown` | task.rs:1588-1601 | 2·GRACE + POLL = 4.02 s | `tasks_shutdown_bound`, `interrupt_and_shutdown_bound` |
| `retire` (`agents delete`, `Agents::shutdown`, a switch), any number of agents | agents/src/lib.rs:481-505 | 2·GRACE + POLL | `retire_bound` |
| `Agents::suspend` | agents/src/lib.rs:832-854 | 3·GRACE + POLL = 6.02 s | `agents_suspend_bound` |
| one conversation suspended, resources within R | conversation.rs:3561-3601 | 5·GRACE + 2·POLL + R | `conversation_suspend_bound` |
| a frontend that owns its work | cli/src/lib.rs:2069-2112, 1269 | TEARDOWN + RUNTIME_SHUTDOWN = 12 s | `frontend_exit_bound` |
| any frontend, once its watchdog is armed | cli/src/lifecycle.rs:175-191 | EXIT_LIMIT = 15 s | `watchdog_bounds_exit` |

The comment "Bounded by about `grace` twice over" (agents/src/lib.rs:819-820)
is exact. The daemon has no deadline of its own around `Server::close`: only
the watchdog. **Refuted:** "one grace, not one per session" (W1).

**Waits resolve: proved for the table.** After `close_inner`
(`cancel_all`, `Activity::close`, `Agent::drop`, `Tasks::shutdown`):

- `close_cancels_everything`: no entry is open, then or later.
- `wait_resolves_after_close`: `result_or_state` (task.rs:1234-1265) answers
  "pending" for no id any more, so every `wait_result`, foreground wait or
  blocking collect, is enabled to return, permanently. The waiter subscribes
  before it inspects (task.rs:1327-1337), so no wakeup is lost.
- `workers_settle_after_close`: under fairness to three runtime steps (the
  runtime drops an aborted task at an await point; `spawn_owned` runs its
  second section; a finished worker runs its synchronous epilogue), every
  worker future is dropped, and with it everything it owns.
  `pending_never_grows` and `a_worker_can_always_go` are the two halves;
  `settle_schedule_exists` shows the fairness can be met.

Other waits, by reading the code (not modelled here; lean-audit models the
request side): an awaited `Answer` is rejected when its request is dropped
(`Waiter::drop`, `crates/agents/src/answer.rs:101-108`); a script's
interpreter checks cancellation every 5 ms in every wait
(`crates/script/src/lib.rs:1063-1069, 1368-1373, 1901-1906`); host-call tasks
die with the execution's `JoinSet` (lib.rs:700, 808). Not covered: the
interpreter thread is not joined, and a native call that does not return holds
it; a future that never yields is never dropped (assumption F-drop, § 6).

### P3. Cancellation propagates to all descendants

- Operations of an agent: `close_cancels_everything` (every entry), and
  `no_orphan_future` (every worker left is aborted).
- Processes: `Process.no_group_outlives_teardown`. When `Scope::terminate` has
  returned, every group whose adoption completed and that is still owned is
  gone or was sent `SIGKILL`, whichever way `Group::adopt_with` (insert, then
  read `closed`: process.rs:549-585) and `terminate_with` (write `closed`,
  then read the groups: 325-328) interleaved. `closed_scope_admits_nothing`: a
  group adopted after the snapshot is killed by the adoption.
  `waited_group_is_gone_or_killed`: members that outlive a signalled leader
  still get the `SIGKILL`. `Registry.one_live_graceful_signal`: overlapping
  stops never both signal a group.
- Agents: `Tree.delete_removes_subtree` (the agent and everything below it
  leave the table in one critical section), `closed_table_is_empty`,
  `stale_build_cannot_install` (a creation started before `attach_root`),
  `dead_creator_cannot_install` (a creation in flight whose creator was
  retired never installs, even after a new agent took the creator's name).
- A script's agents: `Handoffs.hold_released_or_dropped`: what an execution
  holds is released exactly when it finished and dropped (which stops those
  agents' turns, `Owned::drop`, answer.rs:241-247) exactly when it was
  cancelled.
- **Refuted:** D1. Removal from the table is immediate; the turn is not.
- By design, not a failure: `agents stop` and Esc end one turn and its
  attached calls, not child agents or background tasks (lifecycle.md § Stop is
  not delete).

### P4. Nested admission cannot deadlock or exceed bounds

- Bounds: `Tasks.slots_bounded` (at most `MAX_RUNNING` = 8 holders per pool),
  `Script.Submitter.in_flight_bounded` (at most 16 host calls in flight per
  script), `queue_only_when_full`, `pending_accounted` (no admitted call is
  lost), `Script.Admission.interpreters_bounded` (at most four admissions).
- No deadlock on these resources: `Tasks.coordinator_holds_no_permit`,
  `Admission.waiting_script_holds_no_admission`, and
  `Script.no_resource_deadlock`: every wait for a permit or an admission goes
  to a party of strictly lower rank, and the lowest is the outside world. The
  edges are listed in `Script.WaitsFor`, each with the code that makes it; the
  theorem is exactly as good as that list (§ 6, A-edges).
- **Refuted as starvation-freedom:** F1. The ranking says a permit holder
  waits only for the outside world; when that is a server, it waits for ever.
- Outside the claim: N6 (scripts waiting on each other through `tasks.collect`).

### P5. A background task is collected, reported lost, or cancelled

**Live table: proved.**

- `background_task_accounted`: a background task never leaves the table and is
  running, ready (result kept), collected (result handed out exactly once) or
  cancelled. There is no entry that ended without a result anyone received.
- `result_delivered_once`: however collectors race, the stored result is
  handed out at most once; a repeated collect gets a copy marked as such
  (task.rs:1207-1217), which the model does not count.
- `one_notice`, `notice_is_owed` (under `Disciplined`; H1 without it).
- `journal_facts_once`: at most one `TaskStarted` and one `TaskSettled` per
  task, never the second without the first.

**Across a restart: refuted** by which batch the facts ride in (G1, G2, G3).
The repaired queue is proved: `fixed_started_first`, `fixed_start_is_released`,
`fixed_spool_after_result`.

By design: `close_inner` cancels without settling, so a task cancelled by
teardown stays open in its journal and is taken back after a restart; a local
`bash` with `detach: true` is never owned.

### P6. Closing a terminal

- An attached terminal owns no work: `Daemon.detach_leaves_work_running` (an
  attachment that ends changes nothing about the turn, the queue, the owned
  operations or the conversation's place in the daemon).
- Idle reclamation: `reap_only_at_rest`, `watched_is_never_reaped`,
  `reaped_stays_at_rest`. The decision and the lease are taken under the same
  lock (`Hub::live`: conversation.rs:3989-3998 and 4241-4254), so a request
  that got its lease is never reaped under.
- Numbered stops: `stop_spares_later_turns`, `late_stop_is_harmless` ("Quit
  stops a running turn by number": driver.rs:60-66, 310).
- No zombies among owned groups: `Process.hard_kill_reaches_every_owned_group`
  (`kill_all`, the last thing every exit path runs),
  `closed_scope_kills_on_adoption`, and `Deadline.watchdog_bounds_exit`.
- What must be left running: `Process.suspended_detached_is_left_alone`. After
  `suspend_detached`, no teardown path signals a detached group that no stop
  had already taken: not the graceful signal, not the `SIGKILL` at the
  deadline, not `Scope::kill`, not the drop of its guard.
- Limits: N3 (MCP groups), and ownership ends when a leader exits on its own
  (§ 6, A-leader).

### Unproven, and why

- **Worker drop without fairness.** `workers_settle_after_close` needs F-drop
  (§ 6). Nothing can be proved about a future that never yields; the code's
  answer is the timer around the wait, which is proved (`tasks_shutdown_bound`).
- **The repair of F1.** The proposed handoff (give the foreground permit back)
  is advice, not a model: its interplay with work that is still queued at the
  handoff needs a design decision first. The repairs of G1 to G3 and D1 are
  modelled and proved.
- **End to end.** "After a frontend has exited, no process it owned is alive"
  is the composition of `hard_kill_reaches_every_owned_group`,
  `closed_scope_kills_on_adoption`, `no_group_outlives_teardown` and
  `watchdog_bounds_exit`, read together with the exit paths
  (`crates/cli/src/lib.rs:1266-1273, 2107-2112`; `lifecycle.rs:153-188`). It
  is not one theorem: the models are separate, and `SIGKILL` sent is not a
  process gone (the kernel's part).
- **The crash reaper.** A POSIX `sh` script (process.rs:653-674); not modelled.
- **An awaited `Answer` on shutdown.** Read from the code (`Waiter::drop`), not
  proved here: the request side is lean-audit's model.
- **The interpreter thread.** It is not joined; that it ends within a bound
  after cancellation depends on QuickJS calling the interrupt handler.
- **`terminate_scopes_observed`** (the session switch's countdown,
  process.rs:345-401): the same loop with an escalation channel; not modelled
  separately.
- **Turn numbers across a daemon restart.** The terminal renumbers turns under
  a new route so an old stop cannot reach a new loop (daemon.md § Losing the
  daemon); `stop_spares_later_turns` is about one loop.

### The two assumptions lean-audit asked about

- **A-L1** "a foreground call or blocking `tasks collect` always settles":
  true after cancellation or close (`wait_resolves_after_close`), true when
  the work ends, **false as an unconditional liveness claim**: behind a full
  foreground pool it does not start (F1). lean-audit carries "the foreground
  pool is not exhausted by never-ending handed-off work" as a hypothesis.
- **A-L2** "shutdown, delete and stop bring every slot's pending requests to
  `reply_to`/`cancel_requests` exactly once": true for `stop`
  (agents/src/lib.rs:3428-3436, 3515, 3562) and `delete_as` (2079-2101, the
  slot is gone in the same critical section, so the driver's later attempt
  parks: 3471-3476); **false for `Shared::close` and `attach_root`**
  (451-463, 965-977): they answer nothing. Awaited requests are rejected by
  `Waiter::drop`; inbox requests stay owed in the journals.

## 4. Spec and code divergences

| # | spec says | code does | change |
|---|---|---|---|
| V1 | lifecycle.md § Signals: sessions close concurrently, "one grace, not one per session" | `Hub::end_all` closes sequentially (W1) | **code** (decided: join the closes and put a deadline on `resources.close()`, #109) |
| V2 | daemon.md:624-628: "Restarting the daemon closes its conversations and ends their work … nothing resumes the work that was cut off. Handoff and draining are not implemented." | daemon.md:315-362 and lifecycle.md describe, and the code implements, suspension and adoption by the next daemon | **spec**: delete the paragraph or replace it by a pointer to § Continuing work after a restart |
| V3 | lifecycle.md § Signals item 1: a turn is not polled while its processes are signalled | `retire` and `Conversation::close` poll it during the grace (D1) | **code** (stop the turn first, as `shutdown_observed` does), and **spec**: state the rule for every stop that ends a turn, and in agents.md:34 say "their turns are stopped, then their processes get `SIGTERM` …" |
| V4 | lifecycle.md § Background tasks across a restart: every task the model holds a receipt for is recorded and, if it cannot survive, reported lost | not recorded for a background script's later tasks (G1) | **code** |
| V5 | durable.rs:62-63 "Committed in the same batch as the result that names it"; the fold assumes start before settle | `TaskSettled`/`TaskNotified` ride any batch (G2, G3) | **code**; then **spec**: add the ordering as a stated guarantee (§ 5) |
| V6 | task.rs:28-31 and scheduling.md § Work admission: background work cannot starve or exclude foreground calls | handed-off work keeps a foreground permit (F1) | **code**; **spec**: scheduling.md should say what happens to the permit at handoff (§ 5) |
| V7 | lifecycle.md § Process groups and scopes: code that spawns processes from a spawned task "captures the scope first" | the admission task of `admit_with_trace` does not (N2) | **code** (enter the scope as `admit_process` does) |
| V8 | lifecycle.md ownership tree: "MCP sessions ─ stdio server process groups"; "after it, every owned group is `SIGKILL`ed" | MCP groups are not in the root scope; `kill_all` and the reaper miss them (N3) | **code** (decided: adopt them with `Group::adopt` and end them with `Group::terminate`, which also puts them in the root scope, #100) |
| V9 | scheduling.md § Foreground, background: a receipt "clearly says that it acknowledges ownership, not completed work" | a queued call's receipt says "still running after Ns" (N4) | **code** (say "still queued") |

Not divergences, checked: a synchronous `execSync` keeps its interpreter
admission (scripting.md:181-183 says so); a repeated collect returns the
result again, marked (core-tools.md:533); `close_inner` does not settle
(lifecycle.md: tasks are taken back after a restart).

## 5. Proposed spec changes

**As landed.** The text proposed for the spec PR is the branch
`spec/lifecycle` (one commit on `05f323f7`, `docs/specs` only), in the form
the integrator set for all four areas: guarantees that hold today, each with
its fully qualified theorem name, a link and a sentence on what the model
hides; and where the code falls short of a sentence that states the intent,
that sentence kept and followed by the one line `Known gap: #N.`, with no
text for behaviour the code does not have yet. It differs from the drafts
below in four ways. The Known gap lines are that one line, not the sentences
drafted here. The "last sweep" row is part of the paragraph on process groups.
"Each wait has a deadline" (lifecycle.md 65-67) also carries `Known gap:
#109.`, for the close of a session's resources (N5). And "Background tasks
across a restart" carries audit-durable's paragraph
(`Bruh.Durable.Tasks.owed_notice_needs_work`) and its lines for #98 and #114.
The branch also corrects one sentence of scripting.md (734-737), which said
that only an explicit background invocation returns a receipt.

What follows is the audit's own draft, kept as the reasoning behind that
branch.

Draft text. Each paragraph states a guarantee the proofs establish, names the
abstraction, and gives the theorem to link (`proofs/Bruh/Lifecycle/…`). Text
marked *after the fix* states a property that is false today and proved for
the repaired model. Every headline theorem that states a guarantee (59 of the
70) is named in a paragraph below. The other eleven are counterexamples: they
belong to the findings of § 2, and the Known gap lines cite them. They are
the five `code_…` traces,
`handed_off_work_keeps_its_foreground_permit`, `foreground_starvation`
(quoted below as the reason for a change), `end_all_is_sequential`,
`sequential_close_exceeds_watchdog`, `notice_lost_when_drained_observed` and
`interrupt_window`.

### Landing map

Line numbers are those of `05f323f7`, which was still `origin/main` when this
was written. A paragraph that lands **now** is true of today's code and can go
into a spec PR as it stands. A paragraph that lands **with #N** describes the
repaired behaviour and belongs in the PR that fixes that issue: earlier it
would put a false sentence into a spec. A **Known gap** line is the other
half: where a spec sentence states the intent and the code does not meet it
yet, the sentence stays and a line beside it says what the code does today.
It lands now, and the PR that fixes the issue removes it. The links in the
drafts (`../../proofs/…`) resolve from `docs/specs/` as they do from here.

| spec, lines | paragraph below | theorems | lands |
|---|---|---|---|
| lifecycle.md, after 39 | one owner at every instant | `open_task_is_supervised`, `no_orphan_future`, `terminal_is_final`, `tasks_owned`, `tree_is_closed` | now |
| lifecycle.md, after 53 (or after 67, where the deadlines are stated) | the bounds; after the close, nothing is left waiting | `bound_sound`, `grace_loop_bound`, `tasks_shutdown_bound`, `retire_bound`, `agents_suspend_bound`, `conversation_suspend_bound`, `frontend_exit_bound`, `watchdog_bounds_exit`, `close_cancels_everything`, `wait_resolves_after_close`, `workers_settle_after_close`, `pending_never_grows`, `a_worker_can_always_go`, `settle_schedule_exists` | now |
| lifecycle.md, after 197 | no group outlives a completed stop of its scope | `no_group_outlives_teardown`, `closed_scope_admits_nothing`, `closed_scope_kills_on_adoption`, `waited_group_is_gone_or_killed`, `one_live_graceful_signal`, `suspended_detached_is_left_alone` | now |
| lifecycle.md, after 130 | background tasks, for the live table | `background_task_accounted`, `result_delivered_once`, `one_notice`, `notice_is_owed` | now |
| lifecycle.md, after 130 | background tasks, for the journal: the last sentence | `journal_facts_once` | now |
| lifecycle.md, after 130 | background tasks, for the journal: the three clauses before it | `fixed_started_first`, `fixed_start_is_released`, `fixed_spool_after_result` | with #102, #103 and #114 |
| lifecycle.md, 273 | the last sweep | `hard_kill_reaches_every_owned_group`, `closed_scope_kills_on_adoption` | now |
| lifecycle.md, 267-269 | no stop that ends a turn polls it | `fixed_deleted_agent_is_silent` | with #117 (D1) |
| lifecycle.md, 296-298 | sessions close concurrently: the sentence stays (decided) | refuted today: `end_all_is_sequential`, `sequential_close_exceeds_watchdog` | true with #109; until then the Known gap line after 299, now |
| lifecycle.md, 23 | MCP stdio groups are owned groups: the line stays (decided) | none | true with #100; until then the Known gap line after 26, now |
| scheduling.md, 89-94 | the capacity bound; explicit background work | `slots_bounded`, `coordinator_holds_no_permit`, `explicit_background_leaves_foreground_free` | now |
| scheduling.md, 92-94 | the permit at a handoff | none (the repair is not modelled) | with #101 |
| scheduling.md, 43-44 | observing is not owning | `dropping_an_observer_cancels_nothing`, `collecting_open_work_changes_nothing` | now |
| scheduling.md, 241-242 | a result is handed out once | `result_delivered_once` | now |
| scheduling.md, 129-131 | a receipt for queued work says so | none | with #117 (N4) |
| scripting.md, after 730 | bounded and deadlock-free | `in_flight_bounded`, `queue_only_when_full`, `pending_accounted`, `interpreters_bounded`, `waiting_script_holds_no_admission`, `no_resource_deadlock` | now |
| scripting.md, 1155-1159 | handed-over values and holds | `value_has_one_fate`, `nothing_taken_after_end`, `hold_released_or_dropped` | now |
| daemon.md, 20 | a terminal that closes | `detach_leaves_work_running` | now |
| daemon.md, 416-418 | idle reclamation | `reap_only_at_rest`, `watched_is_never_reaped`, `reaped_stays_at_rest` | now |
| daemon.md, 580 | numbered stops | `stop_spares_later_turns`, `late_stop_is_harmless` | now |
| daemon.md, 624-628 | the stale paragraph (V2) | none | now: a correction of the spec alone |
| agents.md, 34 | `delete` stops turns first | `fixed_deleted_agent_is_silent` | with #117 (D1) |
| agents.md, 426-429 | the tree | `delete_removes_subtree`, `closed_table_is_empty`, `stale_build_cannot_install`, `dead_creator_cannot_install`, `tree_is_closed` | now |
| lifecycle.md, after 130 | Known gap: task facts (proposed) | refuted today: `code_start_never_journaled`, `code_settled_before_started`, `code_spool_removed_before_result` | now; removed with #102, #103 and #114 |
| scheduling.md, after 96 | Known gap: the permit at a handoff (proposed) | refuted today: `foreground_starvation` | now; removed with #101 |
| lifecycle.md, after 194 | Known gap: the scope of a process started inside a tool (proposed) | none (reproduced) | now; removed with #117 (N2) |
| agents.md, after 34 | Known gap: a deleted agent's turn (proposed) | refuted today: `code_deleted_agent_acts` | now; removed with #117 (D1) |

### docs/specs/lifecycle.md

**In "The ownership tree", after the paragraph on non-owning edges:**

> **Proved: one owner at every instant.** For the operation table, with one
> step per critical section of `task.rs` and every interleaving of admission,
> the worker, cancellation, promotion, collection and close: an open operation
> of a table that is not closed has a worker that was not aborted and a handle
> that cancels it, installed or about to be by the admitting call
> ([`open_task_is_supervised`](../../proofs/Bruh/Lifecycle/TasksOwn.lean));
> a worker that is running a tool's future has an entry in state `running`, or
> has been aborted, or will be when its handle is installed
> ([`no_orphan_future`](../../proofs/Bruh/Lifecycle/TasksOwn.lean)); and a
> finished, failed or cancelled operation never changes state again
> ([`terminal_is_final`](../../proofs/Bruh/Lifecycle/TasksResults.lean)). The
> first two are readings of one inductive invariant of the table
> (`tasks_owned`). The tool's future is opaque in the model; the runtime may
> drop an aborted worker at any await point. For the agents table, every live
> agent's parent is the
> root or a live agent
> ([`tree_is_closed`](../../proofs/Bruh/Lifecycle/Tree.lean)).

**In "Two phases: graceful, then hard", after the table:**

> **Proved: the bounds.** The await structure of each stop is transcribed into
> a term whose worst case is calculated and proved sound against every
> behaviour of processes, tools, providers and servers
> ([`bound_sound`](../../proofs/Bruh/Lifecycle/Deadline.lean)).
>
> | stop | bound | theorem |
> |---|---|---|
> | `Scope::terminate` | `GRACE` + `POLL` (2.02 s) | `grace_loop_bound` |
> | `Tasks::shutdown` | 2·`GRACE` + `POLL` | `tasks_shutdown_bound` |
> | `agents delete`, `Agents::shutdown`, any number of agents | 2·`GRACE` + `POLL` | `retire_bound` |
> | `Agents::suspend` | 3·`GRACE` + `POLL` | `agents_suspend_bound` |
> | suspension of a hosted conversation whose session resources close within `R` | 5·`GRACE` + 2·`POLL` + `R` | `conversation_suspend_bound` |
> | exit of a frontend that owns its work | `TEARDOWN` + `RUNTIME_SHUTDOWN` (12 s) | `frontend_exit_bound` |
> | any frontend once its watchdog is armed | `EXIT_LIMIT` (15 s) | `watchdog_bounds_exit` |
>
> **Proved: after the close, nothing is left waiting.** Once an operation
> table is closed no operation is open and none can become open
> ([`close_cancels_everything`](../../proofs/Bruh/Lifecycle/TasksOwn.lean)),
> every wait on an operation's result is enabled to return and stays so
> (`wait_resolves_after_close`), and, if the runtime eventually drops an
> aborted task, every operation future is dropped with what it owns
> ([`workers_settle_after_close`](../../proofs/Bruh/Lifecycle/TasksTeardown.lean)).
> The wait for that last part is cut after one grace whether or not the
> runtime is fair. Three facts under it need no assumption: a closed table
> gains no worker (`pending_never_grows`); while a worker is left, a step of
> the runtime that removes one is enabled (`a_worker_can_always_go`); and from
> every closed state a finite schedule of such steps leaves none
> (`settle_schedule_exists`).

**In "Process groups and scopes", at the end:**

> **Proved: no group outlives a completed stop of its scope.** A scope's stop
> writes `closed` and then reads its groups; an adoption inserts its group and
> then reads `closed`. With one step per lock or atomic access and every
> interleaving of adoptions, releases, drops, exits, explicit kills, other
> stops and `suspend_detached`: when `Scope::terminate` has returned, every
> group whose adoption completed and that is still owned is gone or was sent
> `SIGKILL` ([`no_group_outlives_teardown`](../../proofs/Bruh/Lifecycle/Process.lean));
> a group adopted after the stop read the groups is killed by its adoption
> (`closed_scope_admits_nothing`, `closed_scope_kills_on_adoption`); a group
> the stop signalled is tracked until it is empty even if its leader exited
> and released it (`waited_group_is_gone_or_killed`); at any time at most one
> unfinished stop has sent a group its graceful signal
> (`Registry.one_live_graceful_signal`). The exception is the one this
> document makes: once `suspend_detached` was called, no teardown path signals
> a detached group that no stop had already taken
> (`suspended_detached_is_left_alone`). Assumed: a signal reaches the group
> (`sudo` processes are outside), and a pgid is not reused while it is listed.

**In "Signals", lines 296-298** ("every session closes gracefully
(concurrently, so the bound is one grace, not one per session)"): **the
sentence stays.** Decided: #109 is fixed in the code, by joining the closes
and putting a deadline on `resources.close()`. Until that lands, after line
299:

> **Known gap ([#109](https://github.com/birdayz/bruh/issues/109)):** the
> sessions are closed one after another, so the bound is one grace per
> session, and a daemon with enough busy sessions is ended by its watchdog
> after `EXIT_LIMIT` with exit status 1
> ([`end_all_is_sequential`, `sequential_close_exceeds_watchdog`](../../proofs/Bruh/Lifecycle/Deadline.lean)).
> Outside a host shutdown nothing bounds the close of a session's resources.

**In "Signals", item 1, generalize (after the fix of D1):**

> No stop that ends a turn polls that turn while its processes are signalled:
> the frontends drop it first, `agents delete`, `Agents::shutdown` and a
> conversation's close stop it first
> ([`fixed_deleted_agent_is_silent`](../../proofs/Bruh/Lifecycle/Retire.lean)).

**In "Background tasks across a restart", after the first paragraph** (the
first sentence holds today; the second *after the fix* of G1 to G3):

> **Proved, for the live table:** a background task never leaves the table and
> is running, ready with its result kept, collected with its result handed out
> exactly once, or cancelled
> ([`background_task_accounted`](../../proofs/Bruh/Lifecycle/TasksResults.lean),
> `result_delivered_once`); the agent accepts at most one completion notice
> per task (`one_notice`); and a task that ended with an uncollected result
> and an undelivered notice always has its marker queued, given that no marker
> is drained while its task is observed, which the agent's loop guarantees by
> draining only between model steps (`notice_is_owed`).
>
> **Proved, for the journal:** a task's facts begin with its `TaskStarted`,
> which appears once ([`fixed_started_first`](../../proofs/Bruh/Lifecycle/TaskFacts.lean));
> a `TaskStarted` is journaled by the first batch committed at or after its
> receipt's call (`fixed_start_is_released`); and a task's spool is removed
> only with or after the result of the call that collected it
> (`fixed_spool_after_result`). The model is one task's share of the fact
> queue: `take_facts` treats tasks independently. A task produces at most one
> `TaskStarted` and one `TaskSettled`, never the second without the first
> ([`journal_facts_once`](../../proofs/Bruh/Lifecycle/TasksResults.lean)).

**In "Signals", at "after which every owned group is `SIGKILL`ed":**

> **Proved:** the last sweep sends `SIGKILL` to every group its scope owns
> ([`hard_kill_reaches_every_owned_group`](../../proofs/Bruh/Lifecycle/Process.lean)),
> and a group adopted after it is killed by its adoption
> (`closed_scope_kills_on_adoption`). It covers `process::Group`s: detached
> groups are left once the process is suspending.

**In "The ownership tree", line 23** ("MCP sessions … ─ stdio server process
groups"): **the line stays.** Decided: #100 is fixed by adopting MCP stdio
groups with `Group::adopt` and ending them with `Group::terminate`, which also
puts them in the root scope. Until that lands, after the tree (line 26):

> **Known gap ([#100](https://github.com/birdayz/bruh/issues/100)):** MCP
> stdio server groups are not `process::Group`s yet. Their session's close
> and drop end them, waiting for the server process rather than for its
> group; the final sweep, the watchdog and the crash reaper do not reach
> them.

### docs/specs/scheduling.md

**In "Work admission and ownership", after "There is no agent-wide
tool-execution lock …":** (*after the fix* of F1)

> Work that a call hands to the background gives its foreground permit back at
> the handoff and takes a background permit only if one is free; it never
> waits for one. A background task therefore holds no foreground permit, and
> no number of handed-off commands delays a foreground call. Without this the
> opposite is provable: eight handed-off commands that do not end keep every
> later foreground operation queued
> ([`foreground_starvation`](../../proofs/Bruh/Lifecycle/TasksSlots.lean)).

**In "Work admission and ownership", at "Execution capacity and observers are
accounted separately":**

> **Proved:** at most `MAX_RUNNING` operations hold a permit of each pool
> ([`slots_bounded`](../../proofs/Bruh/Lifecycle/TasksSlots.lean)) and a
> coordinator holds none (`coordinator_holds_no_permit`). Work admitted as
> background work draws on the background pool only: with eight background
> commands that never end, a foreground call still starts at once
> (`explicit_background_leaves_foreground_free`, a checked execution of the
> model; in the code, `background_tasks_do_not_starve_foreground_calls`,
> task.rs:2825-2850).

**In "Terms and invariants", at "Wait: observation of an operation …":**

> **Proved:** an observation that ends leaves the operation's state, worker
> and handle as they were
> ([`dropping_an_observer_cancels_nothing`](../../proofs/Bruh/Lifecycle/TasksResults.lean)),
> and a collect that finds the work still queued or running changes nothing
> (`collecting_open_work_changes_nothing`).

**In "Races, completion and failure", at "Several waiters cannot consume the
same final result twice":**

> **Proved:** the stored result of an operation is handed out at most once in
> every interleaving of collectors, completion, cancellation and close
> ([`result_delivered_once`](../../proofs/Bruh/Lifecycle/TasksResults.lean));
> a later collect of a background task gets a copy marked as collected before.

**In "Foreground, background and wait deadlines"** (V9): a receipt for work
that has not started says so ("still queued after Ns").

### docs/specs/scripting.md

**In "Invocation and ownership", after "Operation observers/cancellation
controls consume no execution-capacity slot.":**

> **Proved: bounded and deadlock-free.** A script's host-call window never
> exceeds its bound, queues only while it is full, and loses no admitted call
> ([`Submitter.in_flight_bounded`, `queue_only_when_full`,
> `pending_accounted`](../../proofs/Bruh/Lifecycle/Script.lean)); at most four
> interpreters hold an admission and a script that only waits holds none
> (`Admission.interpreters_bounded`, `waiting_script_holds_no_admission`).
> Among execution permits and interpreter admissions no chain of waits closes
> on itself: each wait goes from a queued operation to a running one, from a
> waiting interpreter to a running one or one in `execSync`, and from those to
> work outside bruh (`no_resource_deadlock`; the edges are the definition
> `WaitsFor`). This is about the runtime's own resources. It does not make a
> wait finite, and a script can still wait on a task that waits on it.

**In "Awaiting agents", at "taking an answer and ending or cancelling the
script are strictly ordered":**

> **Proved:** once the execution has ended, every value handed to it was taken
> by it, dropped with its table or given back to its producer, exactly one of
> the three, and left the table once
> ([`value_has_one_fate`](../../proofs/Bruh/Lifecycle/Handoffs.lean)); nothing
> is taken after the end (`nothing_taken_after_end`); what the execution holds
> is released exactly when it finished and dropped exactly when it was
> cancelled (`hold_released_or_dropped`).

### docs/specs/daemon.md

**At "A terminal that closes unexpectedly takes no daemon-owned work with
it.":**

> **Proved:** an attachment that ends changes nothing about the
> conversation's turn, its queue, its owned operations or its place in the
> daemon ([`detach_leaves_work_running`](../../proofs/Bruh/Lifecycle/Daemon.lean)).

**In "Losing the daemon", at "An attachment counts as a watcher …":**

> **Proved:** idle reclamation closes a conversation only when nobody watches
> it, no request holds it, no turn runs and nothing is queued or owned
> (`reap_only_at_rest`); while an attachment or a request holds it the reaper
> does nothing (`watched_is_never_reaped`); and a reclaimed conversation never
> has work again (`reaped_stays_at_rest`). The model takes the reaper's
> decision and a request's lease as steps of one lock, which is how the hub
> takes them; it assumes work starts only through a request that holds a
> lease.

**In "The attached terminal", at "Quit stops a running turn by number":**

> **Proved:** a stop that names turn `n` leaves a later turn alone
> (`stop_spares_later_turns`, `late_stop_is_harmless`).

**Replace** lines 624-628 (V2). They say that nothing resumes the work a
restart cut off, which "Continuing work after a restart" (lines 315-362 of the
same document) contradicts:

> Replacing a binary does not move live conversations into a successor: a
> restart suspends them, and the next daemon continues their work from their
> journals ([Continuing work after a restart](#continuing-work-after-a-restart)).
> What lived only in the old process is not handed over: a call in flight is
> answered as lost or run again, and a background script is reported lost. See
> [lifecycle](lifecycle.md) for server teardown.

### docs/specs/agents.md

**At `delete` in the operations table** (after the fix of D1): "removes the
agent and every agent below it at once, stops their turns, then ends them
gracefully …".

**In "Persistence", at "One table decides whether a name exists":**

> **Proved:** after `delete`, neither the agent nor any agent below it is in
> the table ([`delete_removes_subtree`](../../proofs/Bruh/Lifecycle/Tree.lean));
> a closed table holds no agent and admits none (`closed_table_is_empty`); a
> creation started before a session switch cannot install after it
> (`stale_build_cannot_install`); and a creation whose creator was retired
> never installs, even after another agent took the creator's name
> (`dead_creator_cannot_install`). The model records each agent's chain of
> ancestors and takes `is_descendant`'s walk to follow it, which
> `tree_is_closed` justifies.

### Known gap lines for the other open issues (proposed)

The two lines above are decided. The same treatment fits the other places
where a sentence of a spec is the intent and the code falls short of it today.
These four are proposals; each lands now and goes with its fix.

**lifecycle.md, "Background tasks across a restart", after line 130** (the
paragraph says a task is recorded "as durable facts committed in the same
batch as the result that names it"):

> **Known gap ([#102](https://github.com/birdayz/bruh/issues/102),
> [#103](https://github.com/birdayz/bruh/issues/103),
> [#114](https://github.com/birdayz/bruh/issues/114)):** a task that a
> background script starts after its own receipt was committed is not
> journaled; a task's `TaskSettled` can be journaled before its
> `TaskStarted`; and a collected task's spool can be removed before the
> result of the collecting call is journaled
> ([`code_start_never_journaled`, `code_settled_before_started`,
> `code_spool_removed_before_result`](../../proofs/Bruh/Lifecycle/TaskFacts.lean)).

**scheduling.md, "Work admission and ownership", after line 96** ("owned
background work cannot exclude later tool calls merely because it is still
running"):

> **Known gap ([#101](https://github.com/birdayz/bruh/issues/101)):** work
> that a call hands to the background after its foreground wait keeps its
> foreground permit, so eight such commands that do not end keep every later
> foreground operation of that agent queued
> ([`foreground_starvation`](../../proofs/Bruh/Lifecycle/TasksSlots.lean)).

**lifecycle.md, "Process groups and scopes", after line 194** ("code that
spawns processes from such tasks captures the scope first"):

> **Known gap ([#117](https://github.com/birdayz/bruh/issues/117)):** the
> admission step of a nested call runs the tool on a task that does not carry
> the scope, so a process a tool starts before it returns is in the root scope
> only: a session-scoped stop neither signals nor counts it.

**agents.md, after the operations table (line 34)**:

> **Known gap ([#117](https://github.com/birdayz/bruh/issues/117)):** between
> its removal and its driver's stop a deleted agent's turn is still polled: a
> call whose process was signalled returns to it, and it can take another
> model step and run another tool during the grace
> ([`code_deleted_agent_acts`](../../proofs/Bruh/Lifecycle/Retire.lean)).

## 6. Assumptions and limits

Every theorem is about a model. These are the places where the model trusts
something it does not prove.

| id | assumption | used by | why it is reasonable, or where it bites |
|---|---|---|---|
| A-atomic | Each action is atomic and actions are totally ordered. | all | Each is one `Mutex` section or one atomic access; where two sections belong together the model splits them (`spawn_owned`, `adopt_with`, `terminate_with`, `build_agent`). The adopt/close race needs only the order the mutex gives, not `SeqCst`. |
| F-drop | The runtime eventually drops an aborted task, runs `spawn_owned`'s second section, and lets a synchronous section finish. | `workers_settle_after_close` | True of tokio for futures that yield. A future that blocks its thread is never dropped; `Tasks::shutdown` then returns at its timer with the worker alive (N5). |
| A-timer | A timer fires on time and `POLL` is positive. | `grace_loop_bound`, `Deadline.*` | Lateness adds to every bound; the watchdog thread is outside the runtime for that reason. |
| A-signal | `kill(-pgid, sig)` reaches the group, and success means the group existed. | `Process.*` | `sudo` processes cannot be signalled (lifecycle.md says so); a reused pgid inside one 20 ms poll would be signalled wrongly. |
| A-leader | A group is owned until its guard is released or dropped. | `no_group_outlives_teardown` (hypothesis `howned`) | A leader that exits on its own releases the group: `cmd &` leaves an unowned process. By design, and the reason "no zombies" is about owned groups. |
| A-one-scope | One scope, one stop. | `Process` | The root scope is another instance; overlapping stops are the environment (`otherStop`) plus `Registry`. |
| Disciplined | No marker is drained while its task is observed. | `notice_is_owed` | Holds by the structure of the agent's loop; H1 is what happens otherwise. |
| A-promote | `promote` is called only on a task the calling invocation admitted. | `journal_facts_once` | The three call sites (`scheduling.rs:73, 82, 116`; `execution.rs:1518`). |
| A-once | A call's result is committed once. | `code_start_never_journaled` | Tool-call ids are unique per journal. |
| A-project | One task's facts are a projection of the fact queue. | `TaskFacts` | `take_facts` partitions `started` element by element and takes `facts` whole. |
| A-edges | `WaitsFor` lists every wait between holders of permits and admissions. | `no_resource_deadlock` | Checked against `task.rs`, `execution.rs`, `script/src/lib.rs`; a tool that waits for a permit while holding one would add an edge. None does: coordinators cannot nest (`execution.rs:674-680, 1520-1522`). |
| A-walk | `is_descendant`'s loop bound suffices and it follows live slots. | `Tree` | `tree_is_closed`; depth is at most 2 (agents.md § Limits). |
| A-life | A creator other than the root carries its incarnation. | `tree_is_closed` | `Agents::tool` (agents/src/lib.rs:924-937); the public `create` with no life is used for the root only. |
| A-lease | Work in a hosted conversation starts only through a request holding a lease. | `reaped_stays_at_rest` | True of `Send` and schedules. A cross-session message does not take one; it lands in the durable inbox and the adoption job reopens the conversation (lean-audit's area). |
| A-await | `Deadline` terms transcribe the awaits of the functions they cite. | `Deadline.*` | Read off the code; `conversationSuspend` leaves out `messaging.close()` and the conversation's helper tasks, which have no deadline of their own. |

Not modelled at all: the crash reaper's shell script; the OOM steering; the
TUI's quit dialog and the embedded host's exit; `sessions.switch` beyond its
scopes; the interpreter's JavaScript side; the browser, desktop and phone
helpers; anything in the journal beyond task facts (audit-durable); requests
and replies (lean-audit); configuration generations (audit-config).

## 7. Model to code

Every definition in the Lean files says in its own doc comment which code it
models, as `file:lines`, or that it exists for the proofs only
("Proof-side"); `check.sh` fails otherwise. Of 174 definitions, 147 cite code
and 27 are proof-side: the generic kit of `Basic.lean`, the invariants and
ranks, and the await algebra of `Deadline.lean` (whose terms each cite the
function they transcribe). Line numbers are those of `05f323f7`. The main
ones:

| Lean | code |
|---|---|
| `Tasks.Task`, `Tasks.State` | `Task`, `Inner` (crates/core/src/task.rs:64-101, 235-255) |
| `Tasks.Worker` | the future of `spawn_owned` (task.rs:1059-1128) |
| `Task.spawned`, `Task.install` | `spawn_owned`'s two critical sections (task.rs:977-1036, 1134-1143) |
| `Task.start`, `Task.finish`, `Task.push` | the worker (task.rs:1061-1081, 1084-1121, 1125-1127) |
| `Task.cancel`, `Task.cancelAttached` | `Tasks::cancel`, `cancel_attached` (task.rs:1480-1516); `Attached` (scheduling.rs:159-171); `NestedWork` (execution.rs:1866-1877) |
| `Task.promote` | `Tasks::promote` (task.rs:1365-1409) |
| `Task.collect` | `result_or_state` (task.rs:1234-1265) |
| `Task.drain`, `Task.drainObserved` | `accept_inbox` (agent.rs:2915-2929), `take_notification` (task.rs:1450-1472) |
| `Task.closeOne`, `Act.close`, `Act.interruptClose` | `close_inner` (task.rs:412-443), `interrupt_and_shutdown` (1597-1601) |
| `Task.restoredLost`, `Task.reattached` | `restore_lost`, `reattach` (task.rs:790-866) |
| `TaskFacts.applyCode` | `take_facts` (task.rs:908-919), `commit_state` (agent.rs:3139-3192), `Durable::apply` (durable.rs:165-181) |
| `Process.Group`, `Process.State` | `Group`, `ScopeInner`, `SUSPENDED` (process.rs:521-525, 231-238, 153) |
| `Group.insert`, `Group.check` | `adopt_with` (process.rs:549-585) |
| `tClose`, `tSnapshot`, `tSignal`, `tFinish` | `terminate_with` (325-328), `teardown_groups` (283-289), `Stopping::signal` (464-479), `terminate_groups` (495-513) |
| `Process.Registry` | `STOPPING`, `Stopping` (process.rs:455-489) |
| `Process.GraceLoop` | `terminate_groups` (process.rs:495-513) |
| `Deadline.*` terms | the functions named in their doc comments |
| `Tree.Table`, `Tree.apply` | `Table`, `build_agent`/`reserve`/`install`, `delete_as`, `Shared::close`, `attach_root` (crates/agents/src/lib.rs:522-552, 1461-1693, 2037-2106, 451-463, 965-1004) |
| `Retire.applyCode` | `delete_as`, `retire` (agents/src/lib.rs:2037-2106, 481-505), `drive` (3428-3436) |
| `Handoffs.apply` | `Handoffs` (crates/core/src/execution/handoffs.rs:55-187) |
| `Script.Submitter` | `Submitter` (crates/script/src/lib.rs:1712-1793) |
| `Script.Admission` | `Admission` and its uses (script/src/lib.rs:642-648, 1027-1074, 1509, 1529, 1899-1938) |
| `Daemon.Conv`, `Daemon.apply` | `Conversation` (crates/web/src/conversation.rs:3214-3218, 3283-3304, 3488-3502, 3604-3643, 4240-4259), `Stopper` and `drive` (crates/core/src/driver.rs:50-74, 293-314) |

## 8. Coordination

- **lean-audit** (agent loop, requests): agreed the shared scaffolding; got
  the answers on A-L1 and A-L2 above.
- **audit-durable** (journal, replay): G1 and G2 handed over as refuted
  hypotheses (their H-task-order, H-receipt); they found G3 on the same queue
  and left it here.
- **audit-config** (configuration, MCP): their lease finding is the other half
  of N5; their MCP teardown finding (#100) is N3's neighbour. Told them what
  `workers_settle_after_close` does and does not discharge of "every lease is
  eventually dropped": it does for a turn's future (dropped before
  `SessionAgent::close` can run) and, under F-drop, for an operation's future;
  it does not say the lease is gone when `resources.close()` starts, because
  `Tasks::shutdown` stops waiting after one grace. Their third finding is a
  wait at startup, not teardown, and not modelled here: an MCP setup task that
  panics is dropped by the reconciler's loop
  (`crates/mcp/src/lib.rs:840-852`) and `Reconciler::settle` never returns,
  so a one-shot would hang before its first model step.
