# RFC 0035 — Durable execution

**Status:** proposed. Supersedes [RFC 0031](0031-resume-after-restart.md).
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
| call `Started`, detached | reattach to its supervisor; spawn it if it never started |
| `Waiting` | nothing: the reply arrives through the inbox |
| outbox not acknowledged | deliver again; the recipient deduplicates |

### Effect classes

Each tool declares one, defaulting to effectful:

- **read-only** — `read`, `grep`, listing, fetching a page: rerun freely.
- **idempotent** — writing known content, keyed API calls: rerun with the key.
- **effectful** — `bash` in-process, deploys: never rerun.
- **detached** — long commands under a supervisor that outlives bruh. The
  supervisor writes a spool (`<session>/calls/<id>/{pid,stdout,stderr,exit}`)
  *before* exec, so "no spool" proves "never started". The new executor reads
  the real exit status instead of reporting an interruption.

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
- `LostOnlyEffectful` — every other class returns its real result after a crash.
- `AcceptedOnce`, `SentOnce` — each input and message is accepted once and sent once.
- `LeaseLive` — only a live executor holds a lease.
- `AttemptsBounded` — crash loops are bounded.
- `ParentNotStranded` — a child that ended a turn has committed its reply.
- `TerminalStable` (action property) — only a new input leaves a terminal state.

**Liveness** (under weak fairness for executors, tools and restarts, and
finitely many exits):

- `Settles` — eventually nothing is working, queued or unsent.
- `InputsAccepted`, `RequestAnswered`, `CallsAnswered`.

Results (TLC 1.8.0, `MaxAttempts = 2`):

| Model | Distinct states | Depth | Result |
|---|---|---|---|
| `SafetyTui` (3 exits) | 4,133,629 | 53 | no error |
| `SafetyDaemon` (3 exits) | 17,817,585 | 53 | no error |
| `LivenessTui` (2 exits) | LIVE_TUI | | |
| `LivenessDaemon` (1 exit) | LIVE_DAEMON | | |

The properties are not vacuous. Each of these deliberate bugs produces a
counterexample:

| Mutation | Caught by |
|---|---|
| rerun an effectful call after an exit | `AtMostOnce` |
| respawn a detached call without checking its spool | `AtMostOnce` |
| end a child's turn without committing its reply | `ParentNotStranded` |
| resume without the attempt bound | `AttemptsBounded` |
| treat an unsent outbox as no work | `RequestAnswered` (liveness) |

Limits of the model: one root, one child, one call per effect class, and
bounded exits. The provider, compaction, goals and cross-session messaging are
abstracted away (messaging follows the same outbox/inbox protocol).

## Storage changes and migration

- New journal facts: `StepStarted`, `CallStarted`, `TurnEnded`,
  `Resumed`, `InputAccepted(id)`, `Outbox(id)`, `Acked(id)`.
  `StepCompleted` and `CallFinished` are the existing assistant and
  tool-result items.
- The durable inbox (above), and a `needs_work` column in the catalog.
- Tool effect classes in the tool registry.
- Migration: an existing journal folds with no `TurnEnded` facts. Its last
  turn is treated as `Ended(Stopped)`, so old sessions never resume by
  surprise. New facts are additive; older binaries refuse the new journal
  version through the existing explicit migration path.

## Implementation order

1. Core: the facts, the fold (`state(journal) -> AgentState`), recovery as a
   pure function of the fold, effect classes.
2. Session store: durable inbox, `needs_work` index, migration.
3. Agents: outbox/ack for requests and replies; `TurnEnded` commits the reply.
4. Executors: the acquire rule in the daemon; the TUI exit choice; adoption.
5. Detached supervisor and spool.
6. Specs updated in the commit that changes behaviour; RFC 0031 withdrawn.

Tests mirror the model's properties against a scripted provider, with exits
injected at every write boundary.
