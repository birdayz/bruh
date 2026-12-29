# Lifecycle and teardown

**Status: implemented.** `bruh_core::process` (process groups, scopes, the
crash reaper), `bruh_core::task::Tasks::shutdown`, `bruh_agents::Agents`
ownership and `shutdown`, and each frontend's exit path. Tests: core
`process::tests`, agents `tests::lifecycle`, web `tests::lifecycle`, and
`crates/cli/tests/lifecycle.rs` (signals and `SIGKILL` against the real binary).

**The agent owns its lifecycle.** Whatever is stopped, closed, deleted, quit,
fails or panics takes everything it started with it: gracefully where there is
time, forcibly as a last resort, and never by relying on someone later
collecting a result.

## The ownership tree

```
frontend session (TUI, plain, one-shot, a web conversation)
└─ root Agent
   ├─ current turn ─ its attached foreground operations
   ├─ operation table (Tasks) ─ background and foreground operations
   │    └─ process Scope ─ process groups (bash, local exec, script child processes)
   ├─ script executions ─ interpreter thread, host-call futures
   ├─ MCP sessions (frontend resources; the daemon's own, mounted) ─ stdio server process groups (in the root scope)
   └─ agents table (owned through the frontend's `Agents` handle)
      └─ child Agent (its driver task) ─ the same subtree, recursively
```

A host may own several conversation subtrees. A [fork](forks.md) has its own
driver, agents, task/process scopes and frontend resources. Provenance is a
historical link, not an ownership edge. Closing one conversation ends only its
subtree; host shutdown closes all conversations and construction jobs under
bounded teardown.

Every edge is ownership: dropping or ending a node ends its subtree. Edges that
are *not* ownership are explicit and non-owning: `task::Activity` (a weak view
of an operation table), the `Agents` handles drivers and `agents` tools hold
(including the root's own tool, which lives in the registry the table holds),
and a `process::Scope` (a set of pgids; holding it keeps nothing alive).

**Proved** for the operation table, with one step per critical section of
`task.rs` and every interleaving of admission, the worker, cancellation,
promotion, collection and close: an open operation of a table that is not
closed has a worker that was not aborted and a handle that cancels it,
installed or about to be by the admitting call
([`Bruh.Lifecycle.Tasks.open_task_is_supervised`](../../proofs/Bruh/Lifecycle/TasksOwn.lean));
a worker running a tool's future has an entry in state `running`, or has been
aborted, or will be when its handle is installed
([`Bruh.Lifecycle.Tasks.no_orphan_future`](../../proofs/Bruh/Lifecycle/TasksOwn.lean));
and a finished, failed or cancelled operation never changes state again
([`Bruh.Lifecycle.Tasks.terminal_is_final`](../../proofs/Bruh/Lifecycle/TasksResults.lean)).
The first two read one inductive invariant
([`Bruh.Lifecycle.Tasks.tasks_owned`](../../proofs/Bruh/Lifecycle/TasksOwn.lean)).
For the agents table, every live agent's parent is the root or a live agent
([`Bruh.Lifecycle.Tree.tree_is_closed`](../../proofs/Bruh/Lifecycle/Tree.lean)).
The model keeps the tool's future opaque, lets the runtime drop an aborted
worker at any await point, and records an agent's ancestors as a list where
the code walks parent names.

`Agents::new` returns the owning handle; its clones own too. When the last one
drops, every agent is stopped and dropped. Without that rule a driver holding
the table that holds its driver would keep an abandoned tree, its operations and
its processes running forever.

## Two phases: graceful, then hard

`Drop` is synchronous, so it can only be the safety net:

| Phase | What happens | Where |
|---|---|---|
| **Hard** (`Drop`) | Abort tasks, drop futures; a dropped `process::Group` sends `SIGKILL` to its whole process group. Runs on cancellation, timeouts, a dropped owner, and during a panic's unwinding. | `process::Group`, `Tasks` (last handle), `Agent`, slot `Driver`, `Agents` owner |
| **Graceful** (`async`, bounded) | Stop the turns of what is being ended (once the driver observes retirement it holds the turn unpolled rather than dropping it, so its calls still reap their processes), close the scope (a process adopted into a closed scope is killed at once), signal every group it owns (normally `SIGTERM`) while the operations that started them still run to reap them, wait until each group is empty or `process::GRACE` (2 s) has passed, `SIGKILL` the rest, then abort/drop as above. | `Scope::terminate`, `Tasks::shutdown`, `Agents::shutdown`/`delete`, `process::shutdown`, frontends |

Graceful stops overlap (at exit the root scope, a session's tasks and its
agents are stopped at once, and every group is in the root too). A group is
signalled once, by the first stop to reach it; a later stop, whatever its
signal, only waits for that group and `SIGKILL`s it after its own grace. A
second `SIGTERM` would land in the handler the first one started, and many
programs read a second interrupt as "quit now". A stop that is dropped
mid-grace lets go of its groups, so the next stop signals them again
(`process::STOPPING`).

**Proved: an agent that is being ended takes no further step.** The steps of
a delete, a change of root, a shutdown and a suspension are in the model in
the order of their code, with the agent's driver and its creation. In every
interleaving, a turn is told to end before its agent's processes are
signalled and before a `delete` that [reaches slot removal](agents.md#durable-agents) returns
([`Bruh.Lifecycle.Retire.turn_stopped_before_signal`](../../proofs/Bruh/Lifecycle/Retire.lean)),
and it takes no step after either
([`Bruh.Lifecycle.Retire.retired_agent_is_silent`](../../proofs/Bruh/Lifecycle/Retire.lean)).
A turn step is one poll of the driver's biased `select!` that reaches the
turn branch. It starts when the driver begins that poll, not when it polls
the inner turn future. If the stop arrives after the driver checks for it,
that same poll can still begin polling the turn even after `delete` returns.
Once the driver observes the stop, it does not poll that turn again.

The agent's operations are not its turn: they keep running through the grace,
a script among them, until their table is closed.
A suspension tells every agent it retires to suspend first: it reads
the table and closes it to new agents in one step, so the agents it asks are
the agents it retires
([`Bruh.Lifecycle.Tree.suspension_gains_no_agent`](../../proofs/Bruh/Lifecycle/Tree.lean),
[`Bruh.Lifecycle.Retire.late_install_is_refused`](../../proofs/Bruh/Lifecycle/Retire.lean)).

Graceful paths: quit, end of input, a handled signal, `agents delete`, a session
switch (`attach_root`), a web conversation's close. Each wait has a deadline;
after it, the hard phase runs regardless of how the processes, tools, providers
or MCP servers behave.

**Proved: the bounds.** The awaits of each stop are transcribed into a term
whose worst case is calculated and proved sound against every behaviour of
processes, tools, providers and servers
([`Bruh.Lifecycle.Deadline.bound_sound`](../../proofs/Bruh/Lifecycle/Deadline.lean)).

| Stop | Bound | Theorem |
|---|---|---|
| `Scope::terminate` | `GRACE` + `POLL` (2.02 s) | [`Bruh.Lifecycle.Process.GraceLoop.grace_loop_bound`](../../proofs/Bruh/Lifecycle/Process.lean) |
| `Tasks::shutdown` | 2·`GRACE` + `POLL` | [`Bruh.Lifecycle.Deadline.tasks_shutdown_bound`](../../proofs/Bruh/Lifecycle/Deadline.lean) |
| `agents delete`, `Agents::shutdown`, any number of agents | 2·`GRACE` + `POLL` | [`Bruh.Lifecycle.Deadline.retire_bound`](../../proofs/Bruh/Lifecycle/Deadline.lean) |
| `Agents::suspend` | 3·`GRACE` + `POLL` | [`Bruh.Lifecycle.Deadline.agents_suspend_bound`](../../proofs/Bruh/Lifecycle/Deadline.lean) |
| Suspension of a hosted conversation, any number of agents | 6·`GRACE` + 2·`POLL` + `RESOURCES_DEADLINE` (16.04 s) | [`Bruh.Lifecycle.Deadline.conversation_suspend_bound`](../../proofs/Bruh/Lifecycle/Deadline.lean) |
| Close of a hosted conversation, any number of agents | 5·`GRACE` + 2·`POLL` + `RESOURCES_DEADLINE` (14.04 s) | [`Bruh.Lifecycle.Deadline.conversation_close_bound`](../../proofs/Bruh/Lifecycle/Deadline.lean) |
| A host's suspension or close of any number of conversations | that of one conversation | [`Bruh.Lifecycle.Deadline.hub_suspend_bound`](../../proofs/Bruh/Lifecycle/Deadline.lean), [`Bruh.Lifecycle.Deadline.hub_close_bound`](../../proofs/Bruh/Lifecycle/Deadline.lean) |
| Exit of a frontend that owns its work | `TEARDOWN` + `RUNTIME_SHUTDOWN` (12 s) | [`Bruh.Lifecycle.Deadline.frontend_exit_bound`](../../proofs/Bruh/Lifecycle/Deadline.lean) |
| Any frontend once its watchdog is armed | `EXIT_LIMIT` (15 s) | [`Bruh.Lifecycle.Deadline.watchdog_bounds_exit`](../../proofs/Bruh/Lifecycle/Deadline.lean) |

`GRACE` is `process::GRACE` and `POLL` the 20 ms at which a stop looks again;
`TEARDOWN` (10 s), `RUNTIME_SHUTDOWN` (2 s) and `EXIT_LIMIT` are the
frontends'; `RESOURCES_DEADLINE` (4 s) is what a hosted session's resources
get to close. The terms are transcribed by hand from the functions they name,
and only awaits take time in the model: synchronous code and scheduling delay
do not. A hosted conversation's close joins its root's task, which closes the
session, together with its watchers; the watchers get `TASKS_DEADLINE` (the
grace) once the conversation is closed, and one still running then (in a
provider's context-window lookup, a browser's status, a journal read) is
aborted: they hold nothing that needs a graceful end. Its session messaging
then gets `TASKS_DEADLINE` to close, after which its server is aborted. The
close records how many watchers it aborted and whether it aborted the
messaging, and reports either as a host diagnostic. The watchers' shared
wait runs alongside the session close and adds nothing to its bound. The
messaging wait follows both and adds one `GRACE`. The model takes as instant
the root's task reaching the close of the session once its loop is told to end.

**Proved: after the close, nothing is left waiting.** Once an operation table
is closed no operation is open and none can become open
([`Bruh.Lifecycle.Tasks.close_cancels_everything`](../../proofs/Bruh/Lifecycle/TasksOwn.lean)),
and every wait on an operation's result is enabled to return and stays so
([`Bruh.Lifecycle.Tasks.wait_resolves_after_close`](../../proofs/Bruh/Lifecycle/TasksOwn.lean)).
If the runtime eventually drops an aborted task, every operation future is
dropped with what it owns
([`Bruh.Lifecycle.Tasks.workers_settle_after_close`](../../proofs/Bruh/Lifecycle/TasksTeardown.lean));
`Tasks::shutdown` stops waiting for that after one grace whether or not the
runtime does. Without that assumption: a closed table gains no worker
([`Bruh.Lifecycle.Tasks.pending_never_grows`](../../proofs/Bruh/Lifecycle/TasksTeardown.lean)),
while a worker is left a step of the runtime that removes one is enabled
([`Bruh.Lifecycle.Tasks.a_worker_can_always_go`](../../proofs/Bruh/Lifecycle/TasksTeardown.lean)),
and from every closed state a finite schedule of such steps leaves none
([`Bruh.Lifecycle.Tasks.settle_schedule_exists`](../../proofs/Bruh/Lifecycle/TasksTeardown.lean)).
A future that never yields is outside the model: the runtime cannot drop it.

A process group is owned only while its leader runs: a leader that exits on its
own releases the group (`Group::release`). What a command deliberately detached
and left behind (`nohup … &` with its output redirected) is not owned. A group
whose leader is signalled is tracked until it is empty, so members that outlive
a `SIGTERM`ed leader still get the `SIGKILL`.

An explicit local Bash `detach: true` starts in a separate OS session and is
never adopted into bruh's scopes or crash reaper. It has no pipes to bruh, no
background task, and a shutdown or crash of bruh does not signal it. A launch
is refused if its owner or the process-wide scope is closing when it begins.
This is not a guarantee against container, service manager, or system shutdown. The
ordinary `background: true` mode keeps ownership; a one-shot run waits for
remaining root background work by default, or stops it when a configured
wait limit expires.

## Detached commands

A local `bash` command ([core tools](core-tools.md#bash)) runs under a
supervisor and its group is *detached* ([RFC 0035](../rfcs/0035-durable-execution.md)):
owned like any other group while bruh runs, so Esc, `tasks cancel`,
`agents delete`, a closed session, a handled signal and a one-shot exit end it
exactly as above, and a crash ends it through the reaper. Its spool still tells
a later bruh how far it got: a command that finished before the crash is
answered with its recorded result instead of being run again, and one that was
killed reads as cut off.

A `bash` call with secrets in its command is not one: it has no supervisor and
no spool ([secrets](secrets.md)), so a suspend stops it and recovery answers it
as lost.

One thing differs, so that a planned hand-off can leave it running for the next
executor to reattach by call id: `process::suspend_detached()` sets a
process-wide, one-way flag and withdraws detached groups from the reaper.
Called before teardown, it makes `Scope::terminate`, `process::shutdown`,
`kill_all`, the observed scope teardown and the drop of a detached `Group`
leave detached groups running. Everything else in the tree is torn down as
before. Without the flag, teardown kills detached groups like any other.

Only the daemon (and `bruh web`) sets it, when a signal ends it: its successor
adopts the suspended turns ([daemon](daemon.md#continuing-work-after-a-restart)),
and its service unit uses `KillMode=process` so systemd leaves them alone. The
frontends that own their work never set it: a TUI that suspends its turn still
ends the commands it started, and `--resume` finds them cut off or finished.

An explicit kill (a timeout, an output cap) is not teardown and still happens.
A scope that is closing still kills a group adopted into it at once, a reattach
included.

Only a command with a durable spool (one beside a session journal, named by a
call of the agent or a nested job) is detached. A supervised command with a
temporary spool is an ordinary group: nothing could reattach it, so a suspend
stops it with everything else rather than leaving it
orphaned.

### Background tasks across a restart

A background task outlives the call that started it: the call's result is only
its receipt. So the task itself is recorded in its agent's journal, as durable
facts: `TaskStarted` (its `future_id`, tool, arguments, the call that started
it and the journal that wrote the fact), `TaskNotified` when its completion
notice is accepted into history, and `TaskSettled` once nothing more can be
asked of it (its result was collected, it was cancelled, or its loss was
reported).

Each fact rides a batch the agent commits anyway, chosen by what justifies it:

- `TaskStarted` is committed with the result of the owning invocation (its
  receipt for a direct background call). A script can consume a nested
  receipt without including it in its own result. If the owning invocation
  already has a committed result, the agent journals the start in its next
  batch. On Linux, a supervised nested local `bash` command instead
  acknowledges its own `TaskStarted` before allowing the command to run,
  whether the script awaits it or starts it independently.
  This record is independent of the script's result, so even an interrupted
  script leaves an operation the agent can identify. No JavaScript runs on
  recovery. The operation has its own spool key, not the script's call id.
- A task's other facts are never journaled before its `TaskStarted`, and keep
  their order.
- `TaskSettled` goes with the result of the call that collected or cancelled
  the task (for a call a script makes, the script's call), or with a later
  batch, never before: until that result is durable, a restart must still find
  the task open. One settled by no call (a reported loss, a teardown) waits
  only for its `TaskStarted`. A collect inside a script that was handed off
  has no journaled result of its own: it uses the script's gate, and its
  output can be lost if the script's output was not collected before restart.

The spool of a settled task is removed only after `TaskSettled` is journaled.
For a direct collecting call this keeps the spool until its output is in the
journal. A call's own spool is not collected with its result while a task of
that call (a command moved to the background after its foreground wait) is
open, so a spool that is gone always means a task that is settled or never
started.

**Proved** of the receipt-gated path in `Tasks::prepare_facts` and
`confirm_facts` for one task in any
sequence of promotions, notices, settlements and batches, including failed
appends: its journal facts begin with its one `TaskStarted`
([`Bruh.Lifecycle.TaskFacts.fixed_started_first`](../../proofs/Bruh/Lifecycle/TaskFacts.lean)),
a `TaskStarted` never waits for a result already committed and the next
successfully appended batch takes one that waits for none
([`Bruh.Lifecycle.TaskFacts.fixed_start_is_released`](../../proofs/Bruh/Lifecycle/TaskFacts.lean)),
and the spool goes only once the collecting call's result is committed
([`Bruh.Lifecycle.TaskFacts.fixed_spool_after_result`](../../proofs/Bruh/Lifecycle/TaskFacts.lean)).
The task table selects facts for a proposed batch without removing them or
releasing its result gates. Only a successful journal append removes the
selected facts and releases those gates. A failed append leaves the facts,
gates, and pending spool cleanup intact. If the journal accepted the batch
but a later catalog or projection step fails, the facts are still committed
and the spools can still be cleaned up. The model checks both retry cases
from #167: a start survives a failed append and a retried settlement closes
the task
([`Bruh.Lifecycle.TaskFacts.retry_commits_task_facts`](../../proofs/Bruh/Lifecycle/TaskFacts.lean)).
The model treats selection through confirmation as one step. Producers that
append facts during the write come after this step: confirmation removes only
the selected positions. It models eligibility for spool cleanup, not filesystem
success or retries, and assumes the gate each settlement is attributed to.

**Proved** for the live table, in every interleaving of collectors,
completion, cancellation and close: a background task never leaves the table
and is running, cancelled, ready with its result kept, or collected with its
result handed out exactly once
([`Bruh.Lifecycle.Tasks.background_task_accounted`](../../proofs/Bruh/Lifecycle/TasksResults.lean),
[`Bruh.Lifecycle.Tasks.result_delivered_once`](../../proofs/Bruh/Lifecycle/TasksResults.lean));
the agent accepts at most one completion notice per task
([`Bruh.Lifecycle.Tasks.one_notice`](../../proofs/Bruh/Lifecycle/TasksResults.lean));
a task that ended with an uncollected result and an undelivered notice has
its completion marker queued or about to be, or is still observed by
something whose end queues it: a marker drained while its task is observed is
queued again by the last observer to go
([`Bruh.Lifecycle.Tasks.notice_is_owed`](../../proofs/Bruh/Lifecycle/TasksResults.lean),
[`Bruh.Lifecycle.Tasks.observed_marker_is_queued_again`](../../proofs/Bruh/Lifecycle/TasksResults.lean));
and the table produces at most one `TaskStarted` and one `TaskSettled` per
task, never the second without the first
([`Bruh.Lifecycle.Tasks.journal_facts_once`](../../proofs/Bruh/Lifecycle/TasksResults.lean)).
The model has the table and each task's worker, not the journal: which batch
carries a fact is outside it.

Replaying a journal (`Agent::recover` and `Agent::resume`) re-registers every
task the journal started and did not settle, under its original `future_id`,
in the new agent's task table. A fact written by another journal is ignored: a
fork copies its source's history but never its tasks. A task the live table
already owns is left alone.

- A task of a *detached* tool started by one of the agent's own calls (local
  `bash`) whose spool is in this journal's `.calls` ran here under a
  supervisor. It runs that call again with its call id, which reattaches it
  exactly as a cut-off detached call is reattached: a recorded exit is its
  result, a live supervisor is adopted and waited for, and a spool with neither
  reads as cut off. Without a local spool, or with arguments naming a computer,
  nothing proves where or whether it ran (it may have run on a computer the
  agent was attached to): it is reported lost like the tasks below, never run
  again. One that did run here is reattached through the tool's local
  executor, whatever computer the agent is attached to now (a computer the
  journal restores is not connected, and would refuse it). When it ends,
  the usual completion notice reaches the model, unless one was delivered before
  the restart, and `tasks collect` with the old id returns its result. A task
  that finished while bruh was down is delivered the same way, at once.
- A supervised nested local job is taken back by its original handle and
  its own spool key on Linux. An awaited command whose script no longer exists
  is taken back as a background job. A missing spool, including a job that
  never got to run, is reported lost. If it disappears during reattachment the tool refuses to
  launch a replacement. Secret-bearing work, remote commands, sudo, and
  unmanaged detach do not receive this kind of spool.
- Every other task (a background `script`, any
  other tool) ran inside the process that ended. Its processes were ordinary
  groups and were stopped with that process. It is re-registered as failed and
  *lost*: its completion notice names it and says it was lost in the restart,
  and collecting it says the same. Its loss is settled when that notice is
  accepted, so it is reported once. One whose completion notice was delivered
  before the restart had finished: it is not announced again, and collecting it
  says its result was not kept.

A journal with a task open in it whose completion notice is still owed stays in
the store's working index after its turn ends (`Durable::needs_work_at` counts
the tasks it recorded itself), so a daemon restart adopts it like a running
turn. A delivered notice no longer needs an executor: only the model's
collect is left, and opening the session later still takes the task back.
For all conditions on removing the marker, see the
[working index](session.md#durable-inbox-and-working-index).

Proved for the fold: a journal state that holds an open task of its own with
no notice recorded needs an executor, whether or not a turn runs
([`Bruh.Durable.Tasks.owed_notice_needs_work`](../../proofs/Bruh/Durable/Tasks.lean)).
The model is `Durable::fold` and `Durable::needs_work_at` transcribed; the
working index itself (its marker files, and who removes one when) is not
modelled.

Whether a reattached command was still running depends on how the last process
ended: a daemon's suspend leaves it running, so it is adopted; a frontend that
owns its work stops it on exit, so `--resume` reports the task cut off. Either way
the model hears about every task it was waiting for.

## Stop is not delete

| Operation | Ends | Keeps |
|---|---|---|
| Esc, web/TUI stop | the current turn and its attached foreground operations (hard: dropped with the turn) | the agent, its conversation, and every operation explicitly handed off (background tasks) |
| `agents stop`, named Stop RPC | the named child's current turn and attached operations, or its idle held replies as stopped | the agent, its conversation, and independent background tasks |
| `tasks cancel` | that operation (hard) | everything else |
| `agents delete` | the agent and its descendants, their operations and processes (graceful) | their journals |
| in-place session replacement, session switch, conversation close | every agent of that session and every operation (graceful; 10 s shared deadline for `sessions.switch` with observed countdown and `Esc` kill-now escalation) | journals |
| select another hosted conversation | only this terminal’s previous watch | all hosted session owners and work |
| host quit | every hosted session and construction job (graceful) | journals |

## Process groups and scopes

Every command bruh runs locally leads its own process group
(`process::isolate`, or `process_group(0)`), so one signal to `-pgid` reaches
the shell and everything it started. `kill(0, …)` and `kill(-1, …)` are refused:
a pgid of 0 or 1 is never signalled.

A `Group` is adopted into the task-local `Scope::current()`: the operation table
of the agent whose operation is running (`Tasks` runs every operation inside its
scope, and every tool call's `Tool::run` too), else the process-wide root scope.
MCP stdio servers are shared by a session's agents and adopted into the root
scope ([MCP](mcp.md#process-ownership)). Every group is also in the root scope.
Task-locals are not inherited by `tokio::spawn`/`JoinSet`, so code that spawns
processes from such tasks captures the scope first (`Scope::current()`,
`Group::adopt_in`, `Scope::enter`).

Escaping the group — `setsid`, a daemon double-fork, a container started through
a daemon, `sudo` processes bruh may not signal — is outside this guarantee.

**Proved: no group outlives a completed stop of its scope.** A scope's stop
writes `closed` and then reads its groups; an adoption inserts its group and
then reads `closed`. With one step per lock or atomic access and every
interleaving of adoptions, releases, drops, exits, explicit kills, other
stops and `suspend_detached`: when `Scope::terminate` has returned, every
group whose adoption completed and that is still owned is gone or was sent
`SIGKILL`
([`Bruh.Lifecycle.Process.no_group_outlives_teardown`](../../proofs/Bruh/Lifecycle/Process.lean));
a group adopted after the stop read the groups is killed by its adoption
([`Bruh.Lifecycle.Process.closed_scope_admits_nothing`](../../proofs/Bruh/Lifecycle/Process.lean),
[`Bruh.Lifecycle.Process.closed_scope_kills_on_adoption`](../../proofs/Bruh/Lifecycle/Process.lean));
a group the stop signalled is tracked until it is empty even if its leader
exited and released it
([`Bruh.Lifecycle.Process.waited_group_is_gone_or_killed`](../../proofs/Bruh/Lifecycle/Process.lean));
at any time at most one unfinished stop has sent a group its graceful signal
([`Bruh.Lifecycle.Process.Registry.one_live_graceful_signal`](../../proofs/Bruh/Lifecycle/Process.lean));
and the hard path (`Scope::kill`, `kill_all`) sends `SIGKILL` to every group
its scope owns
([`Bruh.Lifecycle.Process.hard_kill_reaches_every_owned_group`](../../proofs/Bruh/Lifecycle/Process.lean)).
The exception is the one [detached commands](#detached-commands) make: once
`suspend_detached` was called, no teardown path signals a detached group
that no stop had already taken
([`Bruh.Lifecycle.Process.suspended_detached_is_left_alone`](../../proofs/Bruh/Lifecycle/Process.lean)).
The model takes a signal sent as a signal delivered and a pgid as not reused
while it is listed; that a `SIGKILL`ed process is gone is the kernel's part.

## Out of memory: the command dies, not bruh

A command that exhausts memory — the machine's, or a cgroup limit such as a
container's or a systemd unit's `MemoryMax` — wakes the kernel's OOM killer,
which kills the process with the highest badness (memory use plus
`oom_score_adj`). bruh and its commands share a cgroup, so without a hint a
large bruh is a candidate, and killing it ends the session (observed in a
benchmark container: the model's 2 GB `python3` killed, then bruh).

On Linux every child bruh starts for work sets its own `oom_score_adj` to
1000, the maximum, before it runs anything else, and what it starts inherits
it. A `bash` command's supervisor does it as its first shell command
(`process::oom::SHELL_PREFIX`); every other child between fork and exec
(`process::oom::prefer`). This covers `bash` commands with their supervisor and
everything in their group, detached launches, sudo commands (the value survives
a setuid exec), everything started through `process::isolate` (script child
processes, git helpers, the login-shell `PATH` probe, local computer exec, the
desktop and phone helpers), and MCP stdio servers, which are reconnectable and
must not take bruh down either.
Raising one's own score needs no privilege, and neither does lowering it again
down to the minimum it inherited; only going below that minimum needs
`CAP_SYS_RESOURCE`. A process at 1000 scores at least the whole memory it may
use, more than bruh can, so every such child is taken before bruh. bruh keeps
the score it was given, with one exception: a bruh started by a bruh command
(a nested one-shot, a `bruh review`, a manual test) inherits 1000, would tie
with its own children and lose by size. So before it starts its first child
(`process::oom::below_children`, once), a bruh whose score is 1000 sets it to
500. Both orderings hold: badness is roughly `rss + adj × memory / 1000`, so
the nested bruh goes before an outer bruh at 0 unless the outer one holds half
the memory, and after its own children unless it does. Lowering it further
would tie it with the outer bruh, which would then be killed for its size in
place of the tool it ran. This holds for one level: a bruh started under a
nested bruh also goes to 500 and ties with it, decided by size (rare, and a
score derived from the parent's would need the parent's score, which the
child cannot read once it is raised).

The floor for an unprivileged write is the minimum the process inherited,
which only a privileged writer sets (systemd's `OOMScoreAdjust`), not its
parent's current score; where that minimum is above 500, the nested bruh goes
to the lowest of 600, 700, 800, 900 and 999 it allows.

The score is the machine's, not only bruh's: in a machine-wide OOM these
children go before every other process, not just before bruh, and a detached
launch (`detach: true`) keeps 1000 for as long as it runs, after bruh has
exited. A long-lived service belongs under a service manager, which sets its
own score; resetting it from the service itself to below the inherited
minimum needs privilege.

Not covered: the crash reaper (tiny, and needed if bruh dies anyway); Firefox
and other processes started neither through `process::isolate` nor by the
paths above; a cgroup with `memory.oom.group` set, where the kernel kills the
whole cgroup, bruh included; and a systemd unit with the default
`OOMPolicy=stop`, where systemd stops the unit, bruh included, after the kernel
killed any process in it (a unit running bruh wants `OOMPolicy=continue`).
The cost of `prefer` is that its children are forked rather than
`posix_spawn`ed, which is why the supervisor, the common case, uses the shell.

A tool reports the kill rather than a bare failure: see
[`bash`](core-tools.md#bash). bruh reads its own cgroup's OOM kill count
(`oom_kill` in cgroup v2 `memory.events`, which counts kills in the cgroup
and below it by any OOM killer; `memory.oom_control` in v1;
`process::oom::kills`) when a command starts and when it ends. The cgroup is
the one `/proc/self/cgroup` names, or the mount's root where that path is not
mounted (a container without a cgroup namespace).

macOS has no OOM killer to steer (memory pressure is met by compression, swap
and jetsam, with no per-process score an unprivileged process can raise), so
this is a no-op there and no kill is attributed to memory.

## Signals

TUI, plain, and one-shot modes install handlers for `SIGTERM`, `SIGHUP` (the
terminal closed), `SIGINT` and `SIGQUIT` when the frontend starts. What the
signal does to a running turn depends on whether the human asked to stop
([RFC 0035](../rfcs/0035-durable-execution.md)):

| Signal | TUI, plain | One-shot |
|---|---|---|
| `SIGHUP`, `SIGTERM` | **suspend**: the turn is dropped without being repaired or ended (only `Suspended` is recorded, so the next resume is not a crash attempt), so its journal still says it is running and the next executor (a daemon, or `bruh --resume`) continues it | stop |
| `SIGINT`, `SIGQUIT` | stop: `TurnEnded(Stopped)`, terminal | stop |

A closed terminal that the TUI notices first (its keys end) suspends the same
way, and so does a terminal that fails while a turn runs: neither is the human
asking to stop. Suspending happens *before* anything is killed, so that killing a
tool's process group cannot journal the kill as the call's result.

The first signal:

1. in the TUI, asks the terminal to end through its exit channel
   (`bruh_tui::exit_channel`): it suspends or stops its roots' turns itself, then
   returns, bounded by the teardown deadline. In plain mode every signal drops
   the frontend (and with it the turn) at once, before anything is killed; a
   suspending signal then calls `Agent::suspend`, a stopping one ends the turn
   with `Agent::interrupt`, which answers the calls it left without results.
   The turn is not polled while its processes are signalled: a killed tool
   would return and the turn would take another model step after the human
   asked to stop. The teardown below reaps the processes;
2. drops the frontend (its terminal guards restore the terminal);
3. runs the normal teardown — agents and the root's operations, then MCP (its
   servers end through their own close, before the root scope's shutdown signals
   what is left), compute ports and mounts, computer connections, configuration —
   under one 10 s deadline, after which every owned group is `SIGKILL`ed;
4. skips the resume hint after `SIGHUP` (there is no terminal to print on);
5. exits with `128 + signal`.

Every owned child (one started through `process::isolate`) starts with all
signals at their default disposition, as libuv's children do. bruh stops groups
by signalling them, and a signal that was ignored when bruh started (a
non-interactive shell's background job ignores `SIGINT` and `SIGQUIT`) would
otherwise stay ignored in every child and turn each graceful stop into the
`SIGKILL` after the grace.

A second signal during teardown kills every owned group and exits at once,
except `SIGHUP`: nobody repeats a hangup to hurry bruh, and one closed terminal
can deliver it twice (to the session leader and to the foreground process
group, which bruh can both be), so a later hangup leaves the teardown alone.
In the TUI (in process or on its embedded host), plain and one-shot modes a
hangup that arrives while no signal has ended bruh is recorded as the reason
(exit `128 + SIGHUP`, no resume hint): a frontend that noticed its closed
terminal itself (its keys ended, a write failed) returns before the `SIGHUP`
is handled, which macOS's ptys make common (`Signals::arm_terminal_hard_exit`).
The runtime is then shut down with a 2 s bound (`shutdown_timeout`), so a blocking
job that never returns cannot hold the exit; a final `kill_all` runs after it.

`web` and `daemon` treat the same four signals as their normal stop: every
session closes gracefully (concurrently, so the bound is one grace, not one per
session), a final `process::shutdown` runs, and the process exits 0. A second
signal exits at once. On a suspending stop, the host requests suspension of
all root turns before starting the individual session closes. Each session
requests suspension of its own child agents and waits up to one shared grace
for them to acknowledge before signalling their processes.
A session's resources (MCP servers, computer connections, configuration) get 4 s to close
(`RESOURCES_DEADLINE`, twice the grace); what has not closed by then is dropped.
Proved for the awaits of the close: any number of sessions take what one does,
at most 16.04 s when suspending and 14.04 s when closing
([`Bruh.Lifecycle.Deadline.hub_suspend_bound`](../../proofs/Bruh/Lifecycle/Deadline.lean),
[`Bruh.Lifecycle.Deadline.hub_close_bound`](../../proofs/Bruh/Lifecycle/Deadline.lean)).
The suspension bound alone exceeds the watchdog's `EXIT_LIMIT` (15 s).
The rest of the daemon's stop (the server's
own waits before it, the host's MCP servers and the final `process::shutdown`
after it) shares that budget, and the terminal's embedded host
gives its whole teardown `TEARDOWN` (10 s), less than either figure: a close
that takes its worst case is cut, and the hard phase runs
([`Bruh.Lifecycle.Deadline.conversation_bounds_ms`](../../proofs/Bruh/Lifecycle/Deadline.lean)).

## When bruh dies without running anything

`SIGKILL`, the OOM killer, a crash, or a build with `panic = "abort"` run no
code at all. For that, every adopted group is reported to a **reaper**: a small
POSIX `sh` started on the first adoption, in its own process group (so the
terminal's `SIGINT`/`SIGTSTP`/`SIGHUP` and a `kill` of bruh's group miss it),
ignoring `HUP INT QUIT TERM PIPE TSTP TTIN TTOU`, with `cwd` `/`. bruh writes
`+pgid`/`-pgid` lines into a pipe only bruh holds (close-on-exec; children never
inherit it). When bruh dies the pipe reaches end-of-file, and the reaper sends
`SIGTERM` to every group still listed, waits up to 2 s, and `SIGKILL`s the rest.
On a normal exit the list is already empty and it just exits.

The write end is non-blocking: a reaper that stopped reading costs crash
protection for a group, never a blocked `Drop`. A reaper that died is replaced
on the next adoption (only on a broken pipe; replacing a live one would make it
reap owned groups).

Considered and rejected:

- **`PR_SET_PDEATHSIG`** fires when the *thread* that spawned the child exits,
  not the process. MCP servers are spawned on tokio's blocking pool, whose
  threads exit after 10 s idle; the signal would kill healthy servers. It also
  reaches only the direct child — `bash`, not the `cargo` and `rustc` it
  started — and is Linux-only.
- **A durable registry swept on the next start** (`~/.bruh/run/<pid>.json`)
  leaves orphans running until bruh is next started, possibly never, and needs
  process identity checks against pid reuse. The reaper acts immediately.

Limits: a reaper killed together with bruh (`kill -9` of both, a cgroup-wide
kill) cannot help — though a cgroup-wide kill takes the orphans too. Between a
leader being reaped and its `-pgid` line, a bruh killed in that instant leaves a
stale entry; the reaper would signal a pgid only if it had been reused within
that window. MCP stdio servers are adopted groups like any other, so the reaper
ends them too.

## Panics

The release profile does not set `panic = "abort"`, so a panic unwinds: a
panicking operation is caught (`catch_unwind`) and recorded as a failed task, and
its future — with every `Group` it holds — is dropped; a panicking driver's task
is dropped by tokio with its `Agent`; a panic in `main` drops the runtime and
every task in it. With `panic = "abort"` nothing unwinds and the reaper is what
remains.

## What each frontend guarantees

| Frontend | Normal end | Signal | `SIGKILL`/crash |
|---|---|---|---|
| plain, one-shot | graceful teardown, bounded | graceful teardown, bounded; exit `128+n`; a hangup or `SIGTERM` suspends the turn (plain) rather than stopping it | reaper; the turn stays running in its journal, and `--resume` continues it |
| web, daemon | each conversation closes gracefully (also when idle-reaped, which happens only with no running work and no attachment) | graceful server close, exit 0; a running turn is suspended, not stopped, and the next daemon continues it | reaper; the journal says the turn is running and the next daemon continues it |
| attached terminal ([daemon](daemon.md)) | a running turn is stopped by number, then it detaches; the daemon keeps the conversation | detaches; nothing is stopped | nothing to reap: it owns no work |
| TUI on its embedded host ([daemon](daemon.md#the-embedded-host), RFC 0037) | graceful teardown, bounded. Quitting while the watched turn is running stops it by number and waits for its end; beside a running daemon it asks *(b)ackground / (s)top / (c)ancel*, and background suspends the turn for the daemon to adopt. The host then closes every conversation, watched or not, stopped (or suspended, after *background*) | the host suspends (hangup, `SIGTERM`) or stops (`SIGINT`) its conversations; exit `128+n` | reaper; it is one process: the turn stays running in its journal, and `--resume` continues it |

The plain CLI’s turn-scoped renderer stops accepting events when the core
returns from that turn, then flushes the events it already buffered. It does
not wait for background operations to drop their event senders.

A one-shot run (started with a prompt argument or `--prompt-stdin`) drains accepted inbox
work and still waits for pending child-agent turns. Once the model is idle, it
also waits for its own finite root background tasks: while one is still open, or has
finished with a completion notice not yet delivered, the run stays up, prints
`waiting for N background tasks` to stderr, and delivers each notice as the
next turn, exactly as an interactive session would. The model decides what
follows; a turn that answers without collecting simply ends again. By default
(omitted or null), the wait has no deadline. If configured,
`tools.one_shot.background_wait_secs` sets a deadline that restarts after each
turn; `0` restores stopping at the final answer. This does not change any
operation's own timeout (e.g. `bash.timeout_ms`); a task with no timeout can
hold the run open until interrupted or killed by an outer timeout. It is an
ending in waiting, not a nudge: nothing is sent to the model except the
completion notices the session already produces. Session-owned `bash.service`
processes do not count toward this wait and stop at shutdown. A service that
must outlive the run uses `detach: true` (below).

When nothing is awaited, or the bound expires, the run closes root task
admission and gives its owned process groups `SIGINT` and
up to `process::GRACE` (2 s) to exit, then `SIGKILL`s the rest and cancels
remaining futures. Two seconds matches ordinary graceful shutdown: enough
for most interrupt handlers without leaving a finished command waiting long.
A signal during the wait is handled as during a turn: the first `SIGINT` or
`SIGTERM` starts this graceful teardown, a second one exits at once and kills
every owned group.
Other shutdown paths, including piped-input EOF, keep their existing signals
and do not wait for background tasks.
A user-requested local service that must outlive the invocation may use Bash's
explicit `detach: true`, outside this ownership tree.

### Durable turns in the frontends that own their work

The interactive terminal on its embedded host, the plain line reader and
one-shot runs are executors only while the human is there (RFC 0035):

- **Opening a journal to continue it** (`--resume`, the session picker, a script
  or plain-mode session switch; on an embedded host, the host's open) uses
  `Agent::recover`, so a turn cut off by a
  crash continues once the frontend is up: calls that are safe to repeat run
  again, effectful ones are answered as lost, and a runtime note tells the model.
  Only a call that provably ran on this machine is run again here: a started
  detached call (local `bash`) needs its spool in this journal's `.calls`, as
  a task does above, and an agent the journal shows attached to a computer comes
  back attached, not connected ([computers](computers.md#attachment)), so its
  machine calls are refused rather than run on the controller.
  A fork copies the journal and never continues the source's turn; a one-shot run
  given a new prompt ends the cut-off turn (`Agent::resume`).
- **Quitting mid-turn.** With a daemon answering on its socket (the `--socket`
  or default one), `:q`, Ctrl-D and Ctrl-C ask *(b)ackground / (s)top /
  (c)ancel* when the conversation shown is mid-turn. To background work that
  is running only in an unwatched conversation, select it before quitting.
  Background suspends all conversations and leaves their running journals for
  the daemon's rescan to adopt. Without a daemon, or when quitting from an
  idle conversation, there is no prompt and the host stops its conversations.
  Child agents are suspended with their root (`Agents::suspend`).
  Suspension closes admission to the agent table before it requests suspension
  from the installed agents. Builds already in flight cannot install after that.
  The host waits up to one shared grace for the drivers to acknowledge before
  signalling their processes.
- **Working index.** A running turn, or a journal that still owes a reply, is
  listed in the store's working index, where executors look for work. The
  marker is written before the batch that starts the turn or accepts the
  request; failure to write it rejects the batch. Removal checks all work
  listed in the [session spec](session.md#durable-inbox-and-working-index):
  turns, replies, task notices and queued input. An agent replaying a journal
  reconciles the marker with the fold under its lease, which removes one a
  crash left stale. One-shot runs (`-p`, `--prompt-stdin`) do not add a marker
  for their turn (`Agent::set_working_index(false)`), but replay still clears
  an inherited marker if no work remains. They journal every fact and can
  be continued by name with `--resume`.
- **Startup.** An interactive start with no daemon running looks at the index.
  For each journal whose lease is free and that still needs work it shows one
  notice, "N sessions were interrupted; bruh --resume <path> continues one", and
  resumes nothing. Stale entries are dropped from the index.

Interactive `bruh` attaches to a daemon when one answers on the socket (or with
`--attach`); otherwise it owns its work through an embedded host in the same
process (RFC 0037). Browser and attached terminal watch the same daemon-owned conversation
through `BruhService.Watch`; neither connection owns its work. Replacing the
binary does not transfer that work, and restarting the daemon still closes its
conversations, but a running turn is suspended and continued by the next daemon
([daemon](daemon.md#continuing-work-after-a-restart)); attached terminals
reconnect and reopen them from their journals
([daemon](daemon.md#losing-the-daemon)). Graceful drain and successor handoff
are not implemented; the absence of an exact-build handshake is not a hot-upgrade
guarantee.

### What recovery guarantees

**Proved** for one journal and the executors that take it one after another,
where any step may be the last before an exit (a crash, or a hand-off that
leaves supervised commands running) and the next executor has the journal and
the spools and nothing else. A result is committed when its call returns, also
while other calls of its group still run (the model's step for it is enabled
then:
[`Bruh.Durable.result_commits_beside_a_running_sibling`](../../proofs/Bruh/Durable/Liveness.lean),
and two launched calls reach such a state:
[`Bruh.Durable.parallel_commit_reachable`](../../proofs/Bruh/Durable/Liveness.lean)),
so an exit may come between two of them:

- **The journal is the state.** The state every transition reads is the fold
  of the journal
  ([`Bruh.Durable.Reach.refines`](../../proofs/Bruh/Durable/Machine.lean)), and
  folding a journal and then a batch is folding the journal with the batch
  appended ([`Bruh.Durable.fold_append`](../../proofs/Bruh/Durable/Fold.lean)),
  so what a live agent holds after a commit is what the next executor
  rebuilds. A turn is running exactly when the last turn boundary is
  `TurnStarted`
  ([`Bruh.Durable.fold_working`](../../proofs/Bruh/Durable/Fold.lean)), and a
  reply is owed exactly when the last fact about its request is
  `RequestAccepted`, counting only facts following any history-copy boundary
  ([`Bruh.Durable.fold_owed`](../../proofs/Bruh/Durable/Fold.lean)).
- **Write ahead.** A call whose effect was started is named by a
  `CallsStarted` in the journal
  ([`Bruh.Durable.write_ahead`](../../proofs/Bruh/Durable/Guarantees.lean)), and
  an unanswered call that was started is one the fold reports as started
  ([`Bruh.Durable.started_if_ran`](../../proofs/Bruh/Durable/Guarantees.lean)).
- **At most once.** Whatever the exits and wherever the agent is attached, the
  effect of an effectful call is
  started at most once
  ([`Bruh.Durable.at_most_once_effectful`](../../proofs/Bruh/Durable/Guarantees.lean)),
  and so is a supervised command: a later run of its call finds the spool and
  reattaches, reads the recorded exit, or reports it cut off
  ([`Bruh.Durable.at_most_once_detached`](../../proofs/Bruh/Durable/Guarantees.lean)).
  Read-only and idempotent calls are run again, with no bound on how often.
- **Honest results.** A call answered with its tool's own result was run
  ([`Bruh.Durable.honest_result`](../../proofs/Bruh/Durable/Guarantees.lean)); a
  call is answered as lost only if it was started and its tool is effectful,
  supervised or a machine tool
  ([`Bruh.Durable.lost_only_when_unsafe`](../../proofs/Bruh/Durable/Guarantees.lean));
  only a supervised command is answered as cut off
  ([`Bruh.Durable.cut_off_only_detached`](../../proofs/Bruh/Durable/Guarantees.lean)),
  and only a machine tool is refused for want of its computer
  ([`Bruh.Durable.refused_only_routed`](../../proofs/Bruh/Durable/Guarantees.lean)).
- **Where calls run.** An agent that resumes is on the target its journal last
  recorded, and not connected if that is a computer
  ([`Bruh.Durable.resumed_target`](../../proofs/Bruh/Durable/Target.lean)).
  Until it attaches or detaches by itself, an agent the journal shows on a
  computer starts no machine tool on the controller
  ([`Bruh.Durable.resumed_attached_starts_nothing_here`](../../proofs/Bruh/Durable/Target.lean));
  a machine tool starts on the controller only while the agent's target is
  `local`
  ([`Bruh.Durable.controller_start_is_local`](../../proofs/Bruh/Durable/Target.lean));
  a start on a computer is the call's first start, by an agent that attached
  that computer itself
  ([`Bruh.Durable.remote_start_is_first`](../../proofs/Bruh/Durable/Target.lean)),
  and there is at most one
  ([`Bruh.Durable.remote_at_most_once`](../../proofs/Bruh/Durable/Target.lean));
  and a call started both on a computer and on the controller had the agent's
  target changed while it was in flight
  ([`Bruh.Durable.never_both_unless_moved`](../../proofs/Bruh/Durable/Target.lean)),
  and an effectful or supervised call is never started in both places
  ([`Bruh.Durable.never_both_when_unsafe`](../../proofs/Bruh/Durable/Target.lean);
  [computers](computers.md#attachment)).
- **Rest is rest.** While no turn runs, no call is unanswered
  ([`Bruh.Durable.complete_at_rest`](../../proofs/Bruh/Durable/Guarantees.lean)),
  and a journal at rest starts working again only by accepting input: no
  recovery makes it work
  ([`Bruh.Durable.terminal_stable`](../../proofs/Bruh/Durable/Guarantees.lean)).
- **Recovering twice.** A second recovery, of the journal that already holds
  the first one's batch and with no spool created or removed in between
  (nothing was started, nothing collected), answers nothing more, changes no
  answer and runs the same calls again
  ([`Bruh.Durable.recover_twice`](../../proofs/Bruh/Durable/Replay.lean)); a
  replay that ends the turn leaves the journal at rest with every call
  answered, so the next one writes nothing
  ([`Bruh.Durable.replay_ending_settles`](../../proofs/Bruh/Durable/Replay.lean)).
- **The same phase.** After every accepted input, provider response and tool
  result, the phase recovery derives from history is the phase the live agent
  was in, given that a response which leaves no call open ends with an
  assistant message
  ([`Bruh.Durable.Phase.recovered_eq_live`](../../proofs/Bruh/Durable/Phase.lean)).
  After a response of reasoning only, or a step answered with nothing, the
  live agent is at rest and the recovered one asks the provider once more
  ([`Bruh.Durable.Phase.reasoning_only_differs`](../../proofs/Bruh/Durable/Phase.lean),
  [`Bruh.Durable.Phase.silent_step_differs`](../../proofs/Bruh/Durable/Phase.lean)).
- **A crash loop ends.** A step without progress (no model step, no tool
  result, no turn boundary, no call started for the first time) and without a
  graceful hand-off leaves the attempt count alone (a compaction resets it
  too, and is not a step of the model: this is proved for a turn that is not
  compacted between the recoveries), and an executor taking the
  journal adds one
  ([`Bruh.Durable.no_progress_step`](../../proofs/Bruh/Durable/CrashLoop.lean)).
  So a turn is recovered at most `MAX_ATTEMPTS` (3) times in a row without
  progress, whatever the executors do in between, running calls again included
  ([`Bruh.Durable.crash_loop_bounded`](../../proofs/Bruh/Durable/CrashLoop.lean)),
  and the executor that takes it after that ends it as failed
  ([`Bruh.Durable.exhausted_recovery_fails`](../../proofs/Bruh/Durable/CrashLoop.lean)).
  A graceful hand-off (`Suspended`) starts the count again, so a turn
  survives any number of them
  ([`Bruh.Durable.graceful_handoff_resets_attempts`](../../proofs/Bruh/Durable/CrashLoop.lean)):
  only the other exits count
  ([Bounds](../rfcs/0035-durable-execution.md#bounds)).
- **Progress.** While the executor stays up, takes a step whenever one is
  enabled, and every tool it invoked returns and every supervised command it
  waits for ends, every unanswered call has its result in the journal within
  a number of steps bounded by a measure of the state
  ([`Bruh.Durable.calls_answered`](../../proofs/Bruh/Durable/Liveness.lean)).
  A journal without an executor can always be taken: one of the four ways of
  taking it applies
  ([`Bruh.Durable.recovery_enabled`](../../proofs/Bruh/Durable/Liveness.lean)).
  A turn whose calls are answered and whose model has answered can end
  ([`Bruh.Durable.turn_can_end`](../../proofs/Bruh/Durable/Liveness.lean)).

The model has one journal with one executor at a time (the writer lease is
assumed), call ids that are unique in the journal, a call as an id with an
effect class, turns started by input, and no order among the calls of a group.
A compaction is taken to drop no unanswered call, and a supervised command to
have its spool before it starts ([core tools](core-tools.md#bash)). The
provider and the working index are outside the model, so nothing above says
that a turn finishes or that an executor finds the journal. A computer is
attached or not, with no identity; only a `script` changes that, in flight or
sent to the background, and a script is effectful and not a machine tool. An
agent spawned pinned to a computer starts attached and connected without a
script: the model has that as an attach at most, so what is said above of an
agent that resumes, not connected, is not proved for it. A
tool that runs only on `local` and is refused on a connected computer appears
as a start there, which the code never makes. Each tool has one class of its
own, the same when its call is recovered as when it ran; a tool declared
read-only or idempotent is; and a tool is scheduled alone or in parallel the
same way at recovery as when its step ran.
