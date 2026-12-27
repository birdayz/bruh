# RFC 0035 — Durable execution

**Status:** implemented; the specs (agents, daemon, lifecycle, session,
core-tools, mcp, web) carry the details. Supersedes [RFC 0031](0031-resume-after-restart.md).
The state machine is specified in TLA+ and model checked:
[`0035-durable-execution/DurableExecution.tla`](0035-durable-execution/DurableExecution.tla).
The implementation is modelled in Lean, where the guarantees the specs cite are
proved: [`proofs/Bruh/Durable`](../../proofs/Bruh/Durable.lean).
[Verification](#verification) says where the two models and the code differ.

## Problem

A restart, crash, OOM kill, upgrade or closed terminal ends every running turn.
The journal survives, but the work does not continue: a human has to find every
affected conversation and type "continue". RFC 0031 patched this with a resume
record written beside the journal. This RFC starts over from the ideal: the
journal *is* the execution state, and resuming is not a special path.

## Principles

1. **The journal is the state machine.** An agent's state is a pure fold over
   its journal. Nothing needed to continue lives only in memory.
2. **Write ahead.** Every transition is journaled *before* the effect it
   authorises, and its result after. After an exit, the fold says exactly which
   effects may have happened and which cannot have.
3. **One rule drives everything.** A live executor takes any agent that needs
   work and whose lease is free, and moves it one step. Starting, resuming after
   a crash and adopting an abandoned session are the same rule.
4. **Best effort, honestly reported.** Nothing that is unsafe to repeat runs
   twice. What cannot be known is reported to the model as
   unknown, never guessed.
5. **Terminal is terminal.** Stopped, failed and finished turns are never
   resumed. Only a new input starts work again.

## The state machine

Per agent (root or child). States are derived from the journal:

| State | Meaning | Terminal |
|---|---|---|
| `Idle` | no turn has run yet | yes |
| `Ready` | input accepted; the next model step may start | no |
| `Sampling` | `StepStarted` written; the provider request is in flight | no |
| `Calls` | the step scheduled calls; some are not answered yet | no |
| `Waiting` | `Calls` where only requests to other agents are open (a boundary) | no |
| `Ended(Done \| Stopped \| Failed)` | `TurnEnded` written | yes |

Each call has its own state: `Scheduled → Started → Done(ok | lost | cancelled)`.

An agent **needs work** when it is not terminal, *or* its durable inbox holds an
input it has not accepted, *or* its outbox holds a message not yet acknowledged
by the recipient. The last clause matters: a child that finished and crashed
before delivering its reply is terminal but still needs work (the model check
treats it as such; dropping the clause strands the parent).

### Journal facts

| Fact | Written | Transition |
|---|---|---|
| `InputAccepted(id)` | at a boundary | `Idle/Ended → Ready`; a reply also answers its request call |
| `StepStarted` | before the provider request | `Ready → Sampling` |
| `StepCompleted(items, calls)` | after the response | `Sampling → Calls` (calls `Scheduled`) or `→ Ended(Done)` |
| `CallStarted(id)` | **before** the tool runs | call `Scheduled → Started`; for a request to an agent, the outbox entry in the same batch |
| `CallFinished(id, result)` | after | call `→ Done` |
| (all calls done) | | `Calls → Ready` |
| `TurnEnded(outcome)` | one batch | open calls `cancelled`, processes killed, a child's reply to its request committed to its outbox |
| `Resumed(attempt)` | when an executor takes a non-terminal agent | counts toward the crash-loop bound |
| `Suspended` | when a graceful shutdown hands a running turn over | the next `Resumed` is a hand-off, not a crash: resets the attempt count |
| `Attached(computer)` | with the first batch after the agent's execution target changed | where its calls run; a replay restores it (a computer: attached, not connected); not progress |

Every batch is atomic (`append_records`). Progress facts reset the attempt count.
A `CallStarted` is progress only for a call not started before: recovery
starting a cut-off call again is not, or a host that dies in that call every
time would never run out of attempts. A graceful hand-off (`Suspended`) is
not a crash either: it resets the count, so a long detached command survives
any number of daemon restarts, while a host that keeps crashing still runs out.

The table is the design's vocabulary and the TLA+ model's, except `Suspended`
and `Attached`, which the model does not have. The implementation
writes fewer facts, listed under
[How the implementation maps to the model](#how-the-implementation-maps-to-the-model):
one `CallsStarted { ids }` for a group of calls where the table has a
`CallStarted(id)` per call, no `StepStarted`, and neither `StepCompleted` nor
`CallFinished`, whose places the committed assistant items and tool results
take.

### Recovery

An executor that takes an agent acts only on the fold:

| Found | Action |
|---|---|
| `Ready` | start the step |
| `Sampling` | send the request again (it is a function of history) |
| call `Scheduled` | run it: it provably never ran |
| call `Started`, read-only | run it again |
| call `Started`, idempotent | run it again: its tool declares that the same call, repeated, changes nothing more |
| call `Started`, effectful | answer `lost: may have partly run`; the model decides |
| call `Started`, detached | reattach to its supervisor (its recorded exit, or wait for it); answer `lost` if it was killed before it recorded an exit, or if no local spool proves it ran here (also one cut off between `CallStarted` and creating its spool: safe, if pessimistic) |
| any call of an agent journaled as attached to a computer | the agent comes back attached, not connected: a started machine call is `lost`, an unstarted one is refused (it never ran), and nothing runs on the controller in its place |
| `Waiting` | nothing: the reply arrives through the inbox |
| outbox not acknowledged | deliver again; the recipient deduplicates |

### Effect classes

Each tool declares one, defaulting to effectful:

- **read-only** — `read`, `grep`, listing, fetching a page: rerun freely.
- **idempotent** — writing known content: rerun. No idempotency key is passed:
  the tool declares that the same call, repeated, changes nothing more.
- **effectful** — `bash` in-process, deploys: never rerun.
- **detached** — local commands under a supervisor. The supervisor writes a
  spool (`<journal>.calls/<id>/{pid,stdout,stderr,exit}`) *before* exec, so
  "no spool" proves "never started *here*": a started call without one is
  answered as lost, since it may have run on a computer. A daemon handing its work to the next one
  leaves the command running; the next one reattaches and reads the real exit
  status. Any other exit (a crash, the TUI) still kills it, and a command killed
  before it recorded an exit is reported lost.

## Messaging: transactional outbox, keyed inbox

- Sending (a request to a child, a reply to a parent, a cross-session note)
  writes the message into the sender's journal, in the same batch as the fact
  that caused it.
- Delivery inserts into the recipient's **durable inbox** keyed by message id
  (insert-if-absent), then acknowledges in the sender's journal. An exit in
  between can deliver again; a stable key reconciles a staged awaited reply.
- Human input goes into the same durable inbox, so a message typed during a turn
  survives a crash.
- Acceptance into history is `InputAccepted(id)` and happens once per id.

The inbox is writable without the journal lease (anyone may send; only the
lease holder accepts). Storage, for both backends: `<journal>.inbox/<id>.json`,
one file per entry, written under a temporary name, synced and hard-linked into
place, which never replaces an entry
([session](../specs/session.md#durable-inbox-and-working-index)).

## Executors and ownership

Every agent journal has a lease (`flock`): the kernel releases it when the
process dies, so a dead executor never blocks a live one. An index of journals
that may need work is derived data kept beside the sessions, one marker file
per journal, not in the catalog; an executor folds each listed journal to
decide.

**Daemon.** The durable executor. On start and every 30 s it takes every listed
journal that needs work and whose lease is free. A planned restart (upgrade)
suspends each turn where it is: supervised commands keep running and are
reattached, and a call in flight inside the process is recovered as after a
crash.

**In-process TUI, plain, one-shot.** An executor only while the human is there.
How it ends decides what happens:

| End | Result |
|---|---|
| Esc / stop | `TurnEnded(Stopped)`: terminal |
| `:q` with work running | beside a running daemon, ask: *continue in the background* (release the lease; the daemon adopts) or *stop*; without one, stop |
| crash, `SIGKILL`, terminal closed | non-terminal, lease released by the kernel |

An abandoned agent is adopted by a running daemon. Without one, the next
interactive `bruh` start says how many sessions were interrupted and how to
continue one (`bruh --resume <path>`), and resumes nothing itself. The protocol is
the same in both modes; only who may be the executor differs. Both are model
checked (`Executors = {"tui"}` and `{"daemon", "tui"}`).

## Bounds

- A turn resumed `MaxAttempts` (3) times without a progress fact ends
  `Failed` ("not resumed after a restart: 3 attempts made no progress"), and
  the human is told. With unbounded crashes this still terminates, because
  progress facts are finite; a graceful hand-off (`Suspended`) is not counted.
- Work older than 24 h is not resumed automatically.
- A resumed turn receives a runtime note ("[bruh restarted] … your turn was
  resumed (attempt 1 of 3)", then the calls that were cut off and may have
  partly run, and the calls that are run again), journaled like any input.

## Not durable, by design

The provider stream (re-sent), in-process tool processes (answered `lost`, or
rerun when safe), browser pages, MCP sessions and script interpreters. Making
scripts durable means journaling their host calls and replaying them; that is a
later RFC.

## Verification

`DurableExecution.tla` models a root and a child agent, two human inputs, a
request and its reply, and one call of each effect class, run by executors that
may exit at any point (crash, kill, quit or upgrade look the same). TLC checks:

**Safety** (invariants, every reachable state):

- `AtMostOnce` — effectful, idempotent and detached effects happen at most once.
- `WriteAhead` — no effect without its `CallStarted`.
- `HonestOk` — `ok` means the tool ran or the reply arrived.
- `LostOnlyEffectful` — only an effectful call, or a supervised command that was
  killed, comes back lost; every other call returns its real result.
- `AcceptedOnce`, `SentOnce` — each input and message is accepted once and sent once.
- `LeaseLive` — only a live executor holds a lease.
- `AttemptsBounded` — crash loops are bounded.
- `ParentNotStranded` — a child that ended a turn has committed its reply.
- `TerminalStable` (action property) — only a new input leaves a terminal state.

**Liveness** (under weak fairness for executors, tools and restarts, and
finitely many exits):

- `Settles` — eventually nothing is working, queued or unsent.
- `InputsAccepted`, `RequestAnswered`, `CallsAnswered`.

Exits are modelled as a daemon hand-off (supervised processes survive) or
anything else (they are killed, possibly after doing their work). Results
(TLC 1.8.0, `MaxAttempts = 2`):

| Model | Distinct states | Depth | Result |
|---|---|---|---|
| `SafetyTui` (3 exits) | 7,113,535 | 54 | no error |
| `SafetyDaemon` (3 exits) | 32,516,745 | 54 | no error |
| `LivenessTui` (2 exits) | 2,892,514 | 49 | no error |
| `LivenessDaemon` (1 exit) | 3,377,509 | 44 | no error |

The properties are not vacuous. Each of these deliberate bugs produces a
counterexample (daemon + TUI, 2 exits; the attempt bound needs 3 exits to be
exceeded, so that mutation is checked with 3):

| Mutation | Caught by |
|---|---|
| rerun an effectful call after an exit | `AtMostOnce` |
| respawn a killed detached call instead of reporting it lost | `AtMostOnce` |
| report a killed detached call as finished | `HonestOk` |
| end a child's turn without committing its reply | `ParentNotStranded` |
| resume without the attempt bound | `AttemptsBounded` |
| treat an unsent outbox as no work | `RequestAnswered` (liveness) |

Limits of the model: one root, one child, one call per effect class, and
bounded exits. The provider, compaction, goals and cross-session messaging are
abstracted away (messaging follows the same outbox/inbox protocol).

### The Lean development

[`proofs/Bruh/Durable`](../../proofs/Bruh/Durable.lean) models the
implementation, not the design: the journal file as bytes (`Journal`),
`Durable::fold` transcribed case by case (`Fold`), one agent's executor with
its exits, hand-offs and the four ways a journal is taken (`Machine`, with
`Safety`, `Guarantees`, `Target`, `Replay`, `CrashLoop` and `Liveness` about it), the phase a resumed
turn is in (`Phase`), the durable inbox (`Inbox`) and background tasks
(`Tasks`). Every definition cites the code it models. The guarantees are
stated, with their theorems and with what each model hides, where the specs
describe the behaviour:
[session](../specs/session.md#journal-format-and-explicit-migration) for the
file and the inbox, [lifecycle](../specs/lifecycle.md#what-recovery-guarantees)
for recovery. TLC's properties and the Lean theorems:

| TLC | Lean |
|---|---|
| `AtMostOnce` | `Bruh.Durable.at_most_once_effectful`, `Bruh.Durable.at_most_once_detached`; across an attachment `Bruh.Durable.remote_at_most_once`, `Bruh.Durable.never_both_unless_moved`. Nothing for idempotent calls (item 8 below) |
| `WriteAhead` | `Bruh.Durable.write_ahead` |
| `HonestOk` | `Bruh.Durable.honest_result` |
| `LostOnlyEffectful` | `Bruh.Durable.lost_only_when_unsafe`, `Bruh.Durable.cut_off_only_detached`, `Bruh.Durable.refused_only_routed` |
| `AcceptedOnce` | `Bruh.Durable.Inbox.accepted_once` |
| `AttemptsBounded` | `Bruh.Durable.attempts_bounded` for the counter, `Bruh.Durable.crash_loop_bounded` and `Bruh.Durable.exhausted_recovery_fails` for the restarts that are not graceful hand-offs |
| `ParentNotStranded` | `Bruh.Durable.fold_owed` and `Bruh.Durable.discard_exact`, the journal's half |
| `TerminalStable` | `Bruh.Durable.terminal_stable` |
| `CallsAnswered` | `Bruh.Durable.calls_answered` |
| `LeaseLive`, `SentOnce`, `Settles`, `InputsAccepted`, `RequestAnswered` | none |

### Where the TLA+ model and the code differ

The TLA+ model is the design's: it was written with the first implementation
and has not followed the code since. These are the places where it is too
coarse, or out of date, to see what the code does:

1. `Accept` and `Sample` count as progress. The code has no `StepStarted`, and
   an accepted input does not reset the attempt count.
2. `Retry` and `Spawn` write nothing. The code commits `CallsStarted` again
   for a call it runs again; that resets the attempt count only for a call not
   started before, so a rerun is no progress, as in the model. A graceful
   hand-off writes `Suspended`, which resets it; the model counts only the
   other exits.
3. A call's effect kind is a constant. In the code it is the tool's class on
   the agent's journaled target (`Attached`), which recovery restores before
   it classifies, plus the spool rule for detached calls.
4. Calls start one at a time. The code starts a group with one fact, which
   is as safe; it commits each result when its call returns, as `Finish`
   does.
5. An `Ask` call stays started across exits and is answered by the reply,
   through an outbox and an acknowledgement. In the code a request to an
   agent is an effectful call, answered as lost after an exit, and its reply
   arrives as input. For an awaited reply the destination inbox first stages
   the exact payload without making it runnable. `Replied` follows durable
   transfer. The requester accepts its key in the tool-result batch or on inbox
   delivery, using the existing `InputAccepted` fact. This staged path is not
   modelled by the original accepted/replied proof. TLA+ also has no
   `RequestDiscarded` transition: the implementation can fence a specific
   durable input without accepting it, owe the rejection until `Replied`,
   and park a request in the current executor if the fence cannot be
   confirmed. Lean models the journal and inbox sides separately (`Fold`,
   `Inbox`), not end-to-end delivery of the rejection.
6. Executors act on `NeedsWork`. In the code they act on the working index, a
   separate derived structure the model does not have. It conservatively
   lists journals that need work: see [the working index](#how-the-implementation-maps-to-the-model).
7. Background tasks and held requests are not modelled.
8. An idempotent tool presents the call id as a key, and the world applies a
   key once, so `AtMostOnce` covers idempotent calls. The code passes no key:
   it runs an idempotent call again on the tool's declaration that a repeat
   changes nothing more, and no Lean theorem bounds how often.

## How the implementation maps to the model

The model's steps are coarser than the code's. Like the code, it commits a
result when its call returns, also while a sibling of its group still runs.
The journal facts are the ones that change what recovery may do
(`bruh_core::durable`):

| Fact | Committed | Model step |
|---|---|---|
| `TurnStarted` | prepended to the first batch that leaves rest (the accepted input) | `Accept` from `Idle`/`Ended` |
| `CallsStarted { ids }` | before a batch group of calls runs, rerun calls included; resets the attempt count only when it names a call not started before | `StartCall` |
| `Attached { computer }` | in the first batch after the agent's execution target changed (`local` after a detach): with the result of the call that attached, at the latest with the `CallsStarted` of a call that runs there | where calls run (not modelled in TLA+) |
| `TurnEnded(Done \| Stopped \| Failed)` | with the turn's last records; with an interruption's repairs | `EndTurn`, `Complete` (final) |
| `Resumed { attempt }` | by `Agent::recover`, before anything else it writes | `Acquire` of a working agent |
| `Suspended` | by `Agent::suspend`, the only record of a graceful shutdown; resets the attempt count | a daemon hand-off exit (the model's crash count counts only the others) |
| `InputAccepted { ids }` | in the batch that accepts durable inbox entries | `Accept` |
| `RequestAccepted { from, id }` / `Replied { id }` | with an accepted request / after its reply is in the requester's inbox. | the outbox of a reply |
| `RequestDiscarded { input, from, id, reason }` | before unlinking or answering a discarded unread durable request | exact input suppression plus rejection owed until `Replied`; encoded as an `InputAccepted` with disposition metadata in v3, so older readers still suppress that input |
| `RequestHeld { id, task }` | after a turn that holds request `id` for background task `task` ends; cleared by `Replied` | the outbox of a reply (not modelled) |
| `TaskStarted` / `TaskNotified` / `TaskSettled` | with or after the owning invocation's result / with its completion notice / with or after the collecting or cancelling result, or the notice of loss | a detached call that outlives its turn (not modelled) |

There is no `StepStarted`: recovery treats "ready" and "sampling" alike (send
the request again), so the fact would only cost a write per step. Assistant
items and tool results are the model's `Complete` and `Finish`; they, not
inputs, reset the attempt count, so a turn that crashes the host on every
attempt still runs out of attempts. A result is committed when its call has
returned, not when the rest of its group has: the journal holds a group's
results in the order they returned, which is the order replay reads back, and a
result the user was shown survives an exit while a slower call of its group
still runs.

If the turn is recovered after a silent or reasoning-only response and
before its end was recorded, history has no final assistant message. Recovery
can ask the provider again instead of resting as the original turn would
([`Bruh.Durable.Phase.reasoning_only_differs`](../../proofs/Bruh/Durable/Phase.lean),
[`Bruh.Durable.Phase.silent_step_differs`](../../proofs/Bruh/Durable/Phase.lean)).
The journal does not say which input asked for no answer, so history alone
cannot tell that rest from a step still owed.

- **Recovery** is `Agent::recover`, used by every executor that continues a
  journal: the daemon and web on open, the agents table for children, the TUI
  on `--resume`, the picker and session switches. Plain `resume` (forks,
  one-shot) ends a cut-off turn as `Stopped`.
- **Suspend** is `driver::Root::suspend`, `Agent::suspend` and
  `Agents::suspend`: the loop ends without repairing anything, recording only
  `Suspended`, and `process::suspend_detached` leaves supervised commands
  running.
- **Effect classes**: `Tool::effect`; `read`, `sleep` and `speech` are
  read-only, `write` and `skills` idempotent, local `bash` detached, everything
  else effectful. MCP tools map `readOnlyHint` and `idempotentHint` (with
  `destructiveHint: false`). The class is the tool's on its current target: a
  machine tool routed to a computer, or refused because its computer is not
  connected, is effectful ([core tools](../specs/core-tools.md#effect-class)).
  Recovery first restores the journaled target (`Tool::restore_attachment`),
  so a call cut off on a computer is never classified as local. A started
  detached call without its spool (its own, or its task's
  `<call dir>.task` for `background: true`) is lost: no spool proves it never ran
  *here*, not that it never ran. That rule carries weight: `Attached` rides
  the batch after the change, so a `bash` in the same parallel group as the
  `script` that attached can run on the computer while the journal still
  says `local`. `Attached` is not write-ahead: a machine call that is
  neither effectful nor detached (only `write`, which is exclusive) and is
  in flight while a background script changes the target can, after an exit
  before its result commits, run again on the journal's older target.
  Accepted as residual; closing it would mean journaling the target before
  any call uses it. A started call and an unstarted one never share a group
  when recovery batches the calls again (groups run one after another, so
  only the last started group can have calls left, and what ended it is
  exclusive), which keeps a `script` that attaches from racing a rerun
  `bash`. That assumes each tool's scheduling class is the same at recovery
  as when the step ran; an unknown tool is exclusive, the safe direction.
- **Detached bash**: a POSIX `sh` supervisor writes
  `<journal>.calls/<call id>/{pid,stdout,stderr,exit}` before the command
  runs. Rerunning the call reattaches: a recorded exit is returned without
  running anything, a live supervisor is waited for, and a spool with neither
  reports the command cut off.
- **Background tasks**: a task outlives its call, so it has facts of its own:
  `TaskStarted` (committed with or after the owning invocation's result),
  `TaskNotified` and `TaskSettled`, each gated by what justifies it
  ([lifecycle](../specs/lifecycle.md#background-tasks-across-a-restart)).
  Replaying the journal that
  wrote them re-registers each
  unsettled task under its original `future_id`. A local `bash` task runs its
  call again by call id, against a spool of its own
  (`<journal>.calls/<call dir>.task/`, beside the call's own `<call dir>/`), and so reattaches like a cut-off
  detached call; any other task is reported lost in its completion notice.
  See [lifecycle](../specs/lifecycle.md#background-tasks-across-a-restart).
- **Durable inbox**: `<journal>.inbox/<id>.json`, insert-if-absent by hard
  link. Human input and agent messages are put there when queued; runtime
  notes are not, because recovery regenerates them.
- **The working index** is one marker file per journal in
  `<sessions>/.working/` (a hash of the path), created before the batch that
  starts a turn or accepts a request is committed, or with a queued entry, and
  removed once no turn runs, no reply is owed, the inbox is empty and no
  background task whose completion notice is still owed is open. Removing
  an existing journal's marker requires its lease; scanning also prunes
  markers for missing journals. It is derived and
  conservative; an executor loads and folds each candidate, and reconciles the
  marker with the fold when it replays the journal.
- **Executors**: the daemon (and `bruh web`) adopts on start and every 30 s,
  at most four at a time, skipping journals another writer holds and work
  older than 24 h; `--no-resume` turns adoption off. The TUI asks
  *background / stop / cancel* when quitting mid-turn beside a running daemon,
  and suspends on `SIGHUP`/`SIGTERM`. One-shot runs do not add markers for
  their turns.

## Storage changes and migration

- New journal record kind `durable` (additive; the codec version stays 3).
  A journal written before it has no facts and folds to "not working", so old
  sessions never resume by surprise. An older binary refuses a journal that
  contains the new kind, as it refuses any unknown record kind.
- New sidecars: `<journal>.inbox/`, `<journal>.calls/` and
  `<sessions>/.working/`. Catalog discovery only reads `*.jsonl`.

## Left for later

- `spool::remove_all` has no caller: sessions cannot be deleted through the
  store yet.
- Reply delivery after a restart is at least once: a crash between delivering a
  ordinary (non-keyed) reply and recording `Replied` can deliver it twice.
- The TLA+ model has not followed the implementation:
  [Where the TLA+ model and the code differ](#where-the-tla-model-and-the-code-differ).
- Scripts are effectful: making them durable means journaling their host calls
  and replaying them.
