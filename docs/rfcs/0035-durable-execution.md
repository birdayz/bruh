# RFC 0035 — Durable execution

**Status:** implemented; the specs (agents, daemon, lifecycle, session,
core-tools, mcp, web) carry the details. Supersedes [RFC 0031](0031-resume-after-restart.md).
The state machine is specified in TLA+ and model checked:
[`0035-durable-execution/DurableExecution.tla`](0035-durable-execution/DurableExecution.tla).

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
   twice. What cannot be known is reported to the model as unknown, never
   guessed.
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

Every batch is atomic (`append_records`). Progress facts reset the attempt count.

### Recovery

An executor that takes an agent acts only on the fold:

| Found | Action |
|---|---|
| `Ready` | start the step |
| `Sampling` | send the request again (it is a function of history) |
| call `Scheduled` | run it: it provably never ran |
| call `Started`, read-only | run it again |
| call `Started`, idempotent | run it again with the call id as idempotency key |
| call `Started`, effectful | answer `lost: may have partly run`; the model decides |
| call `Started`, detached | reattach to its supervisor (its recorded exit, or wait for it); spawn it if it never started; answer `lost` if it was killed before it recorded an exit |
| `Waiting` | nothing: the reply arrives through the inbox |
| outbox not acknowledged | deliver again; the recipient deduplicates |

### Effect classes

Each tool declares one, defaulting to effectful:

- **read-only** — `read`, `grep`, listing, fetching a page: rerun freely.
- **idempotent** — writing known content, keyed API calls: rerun with the key.
- **effectful** — `bash` in-process, deploys: never rerun.
- **detached** — local commands under a supervisor. The supervisor writes a
  spool (`<journal>.calls/<id>/{pid,stdout,stderr,exit}`) *before* exec, so
  "no spool" proves "never started". A daemon handing its work to the next one
  leaves the command running; the next one reattaches and reads the real exit
  status. Any other exit (a crash, the TUI) still kills it, and a command killed
  before it recorded an exit is reported lost.

## Messaging: transactional outbox, keyed inbox

- Sending (a request to a child, a reply to a parent, a cross-session note)
  writes the message into the sender's journal, in the same batch as the fact
  that caused it.
- Delivery inserts into the recipient's **durable inbox** keyed by message id
  (insert-if-absent), then acknowledges in the sender's journal. An exit in
  between delivers again; the key makes it a no-op.
- Human input goes into the same durable inbox, so a message typed during a turn
  survives a crash.
- Acceptance into history is `InputAccepted(id)` and happens once per id.

The inbox is writable without the journal lease (anyone may send; only the
lease holder accepts). Storage:

- JSONL backend: `<stem>.inbox/<id>.json`, created with `O_EXCL`.
- SQLite backend: an `inbox` table, primary key `(session, id)`.

## Executors and ownership

Every agent journal has a lease (`flock`): the kernel releases it when the
process dies, so a dead executor never blocks a live one. An index of agents
that need work is derived data in the catalog, rebuilt by folding journals.

**Daemon.** The durable executor. On start, and whenever a lease frees up, it
takes every agent that needs work. A planned restart (upgrade) stops at the next
boundary first, so it costs at most the in-flight provider request.

**In-process TUI, plain, one-shot.** An executor only while the human is there.
How it ends decides what happens:

| End | Result |
|---|---|
| Esc / stop | `TurnEnded(Stopped)`: terminal |
| `:q` with work running | ask: *continue in the background* (release the lease; the daemon adopts) or *stop* |
| crash, `SIGKILL`, terminal closed | non-terminal, lease released by the kernel |

An abandoned agent is adopted by a running daemon. Without one, the next `bruh`
start lists the interrupted sessions and resumes the chosen ones. The protocol is
the same in both modes; only who may be the executor differs. Both are model
checked (`Executors = {"tui"}` and `{"daemon", "tui"}`).

## Bounds

- A turn resumed `MaxAttempts` (3) times without a progress fact ends
  `Failed: kept crashing`, and the human is told. With unbounded crashes this
  still terminates, because progress facts are finite.
- Work older than 24 h is not resumed automatically.
- A resumed turn receives a runtime note ("bruh restarted at …; these calls
  were lost; these requests are still being worked on"), journaled like any
  input.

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

## How the implementation maps to the model

The model's steps are coarser than the code's; the journal facts are the ones
that change what recovery may do (`bruh_core::durable`):

| Fact | Committed | Model step |
|---|---|---|
| `TurnStarted` | prepended to the first batch that leaves rest (the accepted input) | `Accept` from `Idle`/`Ended` |
| `CallsStarted { ids }` | before a batch group of calls runs | `StartCall` |
| `TurnEnded(Done \| Stopped \| Failed)` | with the turn's last records; with an interruption's repairs | `EndTurn`, `Complete` (final) |
| `Resumed { attempt }` | by `Agent::recover`, before anything else it writes | `Acquire` of a working agent |
| `InputAccepted { ids }` | in the batch that accepts durable inbox entries | `Accept` |
| `RequestAccepted { from, id }` / `Replied { id }` | with an accepted request / after its reply is in the requester's inbox | the outbox of a reply |
| `RequestHeld { id, task }` | after a turn that holds request `id` for background task `task` ends; cleared by `Replied` | the outbox of a reply (not modelled) |
| `TaskStarted` / `TaskNotified` / `TaskSettled` | with the receipt of a background task / with its completion notice / once collected, cancelled or reported lost | a detached call that outlives its turn (not modelled) |

There is no `StepStarted`: recovery treats "ready" and "sampling" alike (send
the request again), so the fact would only cost a write per step. Assistant
items and tool results are the model's `Complete` and `Finish`; they, not
inputs, reset the attempt count, so a turn that crashes the host on every
attempt still runs out of attempts.

- **Recovery** is `Agent::recover`, used by every executor that continues a
  journal: the daemon and web on open, the agents table for children, the TUI
  on `--resume`, the picker and session switches. Plain `resume` (forks,
  one-shot) ends a cut-off turn as `Stopped`.
- **Suspend** is `driver::Root::suspend`, `Agent::suspend` and
  `Agents::suspend`: the loop ends without repairing or recording anything,
  and `process::suspend_detached` leaves supervised commands running.
- **Effect classes**: `Tool::effect`; `read` and `sleep` are read-only, `write`
  and `skills` idempotent, local `bash` detached, everything else effectful.
  MCP tools map `readOnlyHint` and `idempotentHint` (with
  `destructiveHint: false`).
- **Detached bash**: a POSIX `sh` supervisor writes
  `<journal>.calls/<call id>/{pid,stdout,stderr,exit}` before the command
  runs. Rerunning the call reattaches: a recorded exit is returned without
  running anything, a live supervisor is waited for, and a spool with neither
  reports the command cut off.
- **Background tasks**: a task outlives its call, so it has facts of its own:
  `TaskStarted` (committed with the receipt that names it), `TaskNotified`
  and `TaskSettled`. Replaying the journal that wrote them re-registers each
  unsettled task under its original `future_id`. A local `bash` task runs its
  call again by call id, against a spool of its own
  (`<journal>.calls/<call dir>.task/`, beside the call's own `<call dir>/`), and so reattaches like a cut-off
  detached call; any other task is reported lost in its completion notice.
  See [lifecycle](../specs/lifecycle.md#background-tasks-across-a-restart).
- **Durable inbox**: `<journal>.inbox/<id>.json`, insert-if-absent by hard
  link. Human input and agent messages are put there when queued; runtime
  notes are not, because recovery regenerates them.
- **The working index** is one marker file per journal in
  `<sessions>/.working/` (a hash of the path), created with `TurnStarted` or a
  queued entry, and removed once no turn runs, the inbox is empty and no
  background task whose completion notice is still owed is open. It is
  derived and conservative; an executor loads and folds each candidate.
- **Executors**: the daemon (and `bruh web`) adopts on start and every 30 s,
  at most four at a time, skipping journals another writer holds and work
  older than 24 h; `--no-resume` turns adoption off. The TUI asks
  *background / stop / cancel* when quitting mid-turn beside a running daemon,
  and suspends on `SIGHUP`/`SIGTERM`. One-shot runs are never indexed.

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
  reply and recording `Replied` can deliver it twice.
- Scripts are effectful: making them durable means journaling their host calls
  and replaying them.
