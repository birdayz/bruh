# RFC 0031 — Resume interrupted work after a restart

**Status:** superseded by [RFC 0035](0035-durable-execution.md). Supersedes "a restart cancels running turns" in
[daemon](../specs/daemon.md#running-as-a-service) and "the work the restart cut
off is not resumed" in [RFC 0028](0028-attached-terminal.md). Complements, and
does not replace, `bruh daemon --drain` ([TODO](../TODO.md)).

## Problem

A `bruh daemon` or `bruh web` restart ends every running turn. That covers an
upgrade (`just install` and the upgrade path unit), a crash, the OOM killer and a
reboot. Journals survive and browsers and terminals reconnect, but the work does
not continue:

- Every running turn of the root and of each agent is dropped. Its unanswered
  calls are repaired as `(interrupted by the user)`, though the user did
  nothing.
- Input that was queued but not yet accepted exists only in memory, so it is lost
  ([input](../specs/input.md#the-roots-loop): "Queued entries are … not
  persisted"). Examples are a message typed while the turn ran, or a child's reply
  waiting for the root's next boundary.
- A child that the shutdown stops answers its requests with `NAME was stopped`.
  Either its parent accepts that answer during teardown, or the answer is lost
  with the parent's inbox. Either way the tree stalls: the parent waits for a
  reply that never comes, or believes the work was abandoned.
- Background tasks are killed. A model that went idle to wait for a task's
  notification waits forever.
- Reopening pauses an active goal ("session restored; explicit resume
  required").
- After a crash, nothing records which conversations were working.

The human has to find every affected conversation, see where it stopped, and
type "continue". With auto-restart on upgrade, every install does this to every
running conversation.

## Goal

A host that comes back continues what it was doing when it went away, as if the
restart had been a pause:

1. At startup, the host itself reopens every conversation that had work in
   progress. No browser or terminal has to open it.
2. Every agent that was mid-turn continues, and is told what happened.
3. Input that was queued but not accepted is delivered in its original order.
4. Each request an agent was working on is answered exactly once, by the
   continued work.
5. bruh executes nothing again. A tool call that was cut off is reported, not
   repeated, and the model decides what to do about it.
6. Resumption is bounded. A conversation that keeps crashing the host, or a
   record that is too old, is not resumed, and the human is told why.

Non-goals:

- **Draining and handoff.** `--drain` avoids interruptions it can wait out.
  This RFC covers what draining cannot: crashes, and turns longer than any drain
  deadline.
- **In-process frontends.** `bruh`, plain mode and one-shot run in the human's
  terminal, and nothing brings that back by itself. They write no resume records.
  When they open a journal, its record is consumed (§1).
- **Process state.** Background processes, provider streams, scripts, browser
  pages and MCP sessions do not survive their process. They are reported as
  lost, not restored.
- **Cross-session messaging.** Unchanged. Losing the owner already turns
  unresolved receipts into an interrupted outcome
  ([session messaging](../specs/session-messaging.md)), and they are not
  replayed.

## Terms

- **Host**: `bruh_web::Server`, in `bruh daemon` and `bruh web`. It owns
  conversations and holds the writer lease on each one's journal.
- **Busy**: an agent (the root or a child) is busy when any of these holds:
  - its phase is not idle;
  - its inbox holds conversation input;
  - a turn it is running holds requests that have not been answered yet;
  - it owns background operations that are still running, or finished with a
    result nobody has collected.

  A conversation is busy while any of its agents is. This is the existing
  idle-reclamation test (`Conversation::idle_for`) without its watcher and
  timer terms.
- **Resume record**: `<journal stem>.resume.json`, next to the root journal and
  its `settings.json`.

## Design

### 1. The resume record

A conversation has a resume record while it is busy, and keeps it after its host
stopped while it was busy. Only the host holding the root journal's writer lease
writes the record:

```json
{
  "version": 1,
  "host": { "pid": 4242, "started": "2026-11-25T12:00:03Z" },
  "updated": "2026-11-25T13:41:07Z",
  "clean": true,
  "interrupted": "2026-11-25T13:41:07Z",
  "crashes": 0,
  "agents": [
    { "name": "root", "turn": true, "requests": [],
      "input": [ … ],
      "tasks": [ { "id": 2, "tool": "bash", "state": "running",
                   "summary": "cargo test --workspace" } ] },
    { "name": "lead", "turn": true,
      "requests": [ { "id": 4, "from": "root" } ],
      "input": [], "tasks": [] }
  ]
}
```

The fields:

- `turn`: the agent was mid-turn.
- `requests`: requests its running turn had consumed but not yet answered.
- `input`: its carried inbox input (below).
- `tasks`: its outstanding background operations.
- `clean`: a host shutdown wrote this record.
- `interrupted`: when that shutdown began. It is absent after a crash.

**Carried input.** Core's `Inbox::carry()` and `Inbox::restore()` export and
re-queue conversation input as a serializable value. That input is:

- human messages;
- prepared plugin input;
- agent notes, requests and replies, each with its request identity;
- queued configure and compact actions.

Task markers are not carried: the tasks are gone, and the resume note reports
them. A pending `sessions.switch` is not carried either; it is cancelled, as a
turn that does not end cleanly cancels it today. Entries for a stale generation
are never exported.

**Writing.**

- Each conversation has one writer task. The latest state wins (a `watch`
  channel), and each write is an atomic replace (a temporary file in the same
  directory, then `rename`), with the journal's permissions. Writes run off the
  async workers, and a turn never waits for one.
- A write follows each busy transition and each change to carried input, held
  requests or tasks. These are rare enough that no debounce is needed.
- The record is removed when the conversation stops being busy, and when it is
  closed for any reason other than host shutdown: a session switch, or deleting
  its agents.
- A record is at most 8 MiB serialized. Carried input beyond that is cut at an
  entry boundary, and the resume note says how many entries were dropped.

**Lease rule (session store).** Core defines where the record lives
(`bruh_core::session::resume_path(journal)`) and who may touch it. The host
defines what it contains.

- Taking a journal's lease with the ordinary `open` or `open_and_load`
  removes its resume record. Whoever continues a journal another way (an
  in-process `bruh --resume`, a one-shot run) has taken over its work, and the
  record no longer describes the journal's tail.
- `SessionStore::open_resuming` is new, for both local backends. It takes the
  lease and returns the record without removing it. The host uses it for every
  open, and from then on the record is the host's to keep or remove.
- Read-only loads never touch the record. These include a fork from a saved
  source, `sessions.read` and listing.

### 2. Host shutdown: hold, record, teardown

`Server::close` (on a signal or an upgrade restart) closes conversations as it
does today. A busy conversation first goes through these steps:

1. **Hold.** Every agent in the conversation stops at its next boundary: it
   starts no new provider request, no further call from the current batch, and
   accepts no input into history. Work already running keeps running into the
   teardown, whether a provider stream or a tool and its processes. A stream that
   finishes during the grace period is committed, and may even end the turn
   cleanly. Producers may still enqueue, but nothing enqueued is accepted. In
   core, this is a hold on `Inbox`. The step loop checks it where it already
   checks input eligibility, and before dispatching each call. Today's switch
   seal only applies at the top of the loop.
2. **Record.** Capture the busy state: carried input from every inbox, held
   requests, tasks, and which agents are mid-turn. Write it with `clean: true`,
   `interrupted: <now>` and `crashes: 0`. The write is awaited, within the
   shutdown deadline.
3. **Teardown.** As [lifecycle](../specs/lifecycle.md) specifies (`SIGTERM`,
   the grace period, `SIGKILL`, drop), with two differences:
   - Interrupted calls are answered `(interrupted: bruh shut down)`, not
     `(interrupted by the user)`. The driver and the agents table pass the
     shutdown reason, not the stop reason.
   - A child stopped by host shutdown answers none of its requests. They are
     held in the record and answered by the resumed work. Today the child
     answers `NAME was stopped`.
4. **Keep.** The record survives. The idle transitions that teardown itself
   causes do not remove it.

Acceptance stops in step 1, before the snapshot in step 2. So across a clean
shutdown, every queued entry is in exactly one place: the journal or the record.

A conversation that is not busy at shutdown has no record, and closes as it
does today.

### 3. Crash

Nothing runs. The record on disk is the last one written. It has
`clean: false` and describes the busy state as of a few milliseconds before the
crash. When the journal is reopened, its own repair answers unanswered calls
`(interrupted)`, as it does today.

This has two limits:

- Input queued in the last write interval before the crash may be missing from
  the record. Input accepted in that interval may still be in the record, and be
  delivered a second time.
- The moment of the crash is unknown. The record's `updated` time stands in
  for it.

### 4. Startup: find and resume

Once its listeners are bound, the host starts one job:

1. List `<session directory>/*.resume.json`. If a record's journal is gone,
   remove the record.
2. Read each record without taking the lease. Skip the ones it will not honor
   (§5). A later open reports those.
3. Open the rest through the hub, exactly as a `Watch` would, at most four at a
   time. A browser that opens the same conversation meanwhile therefore joins
   it, rather than racing it.
   - If another process holds the journal (`InUse`, `ABORTED`), skip it and
     leave the record alone: the lease holder owns it.
   - If the open fails (the provider is not ready, the journal cannot be read),
     the record stays for the next start. The age limit ends these retries.
4. Before queuing resume notes, wait until every host MCP server has finished
   its first application, at most 30 s. "Finished" means ready, failed or waiting
   for authorization, so a continued turn does not find its tools missing.
   Opening a conversation still never waits for MCP.

Every open uses the same path: a browser link, an attached terminal
reconnecting, or the startup job. Whichever of them opens a conversation with a
record that is honored resumes it.

### 5. Honoring a record

After `open_resuming`, while holding the lease:

- If `clean` is false, increment `crashes`.
- **Not honored** when any of these holds:
  - the version is unknown;
  - `crashes` is 3 or more, so a conversation is resumed after at most two
    consecutive crashes;
  - the record is more than 24 hours old, measured from `interrupted`, or from
    `updated` if there is none;
  - the host runs with `--no-resume`.

  Then the record is removed, and the conversation opens as it does today, with
  one notice: `not resumed after the restart: <reason>`.
- **Honored:**
  1. Replay with `Recovery::Continue`. This is `Agent::resume`, but the
     selected stop policy is not paused, so an active goal stays active, and
     repairs read `(interrupted: bruh restarted)`. A plain reopen keeps
     `Recovery::Inspect`, today's behaviour.
  2. Restore agents as today: idle, parents first. An agent that cannot be
     reopened yet (its pinned computer is down) keeps its part of the record
     until it reopens.
  3. For each agent, parents first:
     - re-admit its held requests, which the turn the note starts then answers,
       once, as if it had consumed them live;
     - queue the resume note, if it was mid-turn or lost tasks;
     - queue its carried input, in order.
  4. Normal tracking under the new host then rewrites the record, with
     `clean: false` and `crashes` kept. A later clean shutdown resets
     `crashes` to 0. The record disappears once the conversation stops being
     busy.

**The resume note.** It is runtime input (`MessageOrigin::Runtime`) and owed,
and is journaled like any accepted input. The human sees in the transcript what
happened, and the model has it in context:

```
[bruh restarted] bruh shut down at 13:41:07 while you were working and started again at 13:41:12.
- Tool calls that were still running were cut off and answered "(interrupted: bruh shut down)". They may have partly run: check their effects before repeating them.
- Background tasks lost with the restart: 2 (bash: cargo test --workspace, was running).
- Agents resuming your requests; their replies will come to your inbox: lead (#4).
Continue where you left off.
```

- Lines that do not apply are left out.
- After a crash, the first line reads
  `bruh stopped unexpectedly (last seen 13:41:07) …`.
- If a lost task kept its output in a file, the note names that file.
- An agent that was idle but lost tasks gets only the tasks line, ending
  "decide whether to start them again" rather than "continue".
- The agents line exists so that a parent does not ask its children again for
  work they are already resuming.

### 6. Frontends

- **Browser and attached terminal.** They reconnect as they do today. `Watch`
  shows the conversation running, and the note appears as a runtime entry in the
  transcript. The terminal's reconnect line already says when the daemon
  reopened the conversation from its journal. It adds
  `resumed after the restart` when the snapshot shows the root's turn running.
- **Records that are not honored.** The notice is for display on open and is
  not journaled.
- **`--no-resume`.** `bruh daemon --no-resume` and `bruh web --no-resume` keep
  writing records, but honor none of them. `bruh service install` passes the
  flag through like any other daemon option.

## What does not change

- Foreground and background semantics, input boundaries, and one provider
  request per agent at a time ([scheduling](../specs/scheduling.md)).
- No tool is retried. The model still sees `MayHaveRun`.
- A human stop, a failed turn and a paused (poisoned) agent are outcomes, not
  interruptions. The agent becomes idle, or paused, and gets no note. A paused
  agent's carried input is still carried, because reopening is its documented
  recovery.
- A session switch and idle reclamation are deliberate ends. They leave no
  record.

## Spec changes when implemented

- **lifecycle:** add the shutdown hold, the shutdown repair reason, and the
  record surviving teardown. In "What each frontend guarantees", web and the
  daemon resume after a signal or a crash.
- **daemon:** in Upgrades, "a restart cancels running turns" becomes "pauses
  and resumes them". Add the startup job, `--no-resume` and the new reconnect
  line.
- **web:** in Ownership and persistence, add the resume record and the startup
  job.
- **input:** queued entries are still not history, but a host carries them
  across a restart.
- **agents:** "A turn cut off by the process exiting is repaired like any
  interrupted session; nothing was waiting on it any more" now holds only for
  in-process frontends. Add held requests across a restart, and that host
  shutdown does not answer them.
- **goal:** "Opening a session never … autonomously resumes work" gets one
  exception, `Recovery::Continue`.
- **scheduling:** "restart recovery is a separate contract" now points here.
- **session:** add the resume-record lease rule.
- **RFC 0028:** the restart paragraph points here.

## Implementation order

The uncommitted `sessions.switch` work currently in the checkout changes the
driver, the inbox and `conversation.rs`. This starts after that work lands.

1. **Core:**
   - the shutdown repair reason;
   - the inbox hold;
   - `Inbox::carry` and `Inbox::restore`;
   - `Recovery::{Inspect, Continue}`;
   - `session::resume_path`, and the lease rule on `SessionStore`
     (`open_resuming`).
2. **Session store:** `open_resuming` and record removal on ordinary opens, in
   both local backends.
3. **Agents:**
   - exporting and re-admitting held requests;
   - not answering requests on host shutdown;
   - each agent's busy state, carried input and tasks.
4. **Web host:**
   - the record writer;
   - shutdown ordering;
   - the startup job;
   - honoring records, and the notice;
   - `--no-resume`.
5. **Specs:** each change above, updated in the commit that changes the
   behaviour.

## Tests

Everything runs against a scripted provider, with no network:

- A clean shutdown during a tool call writes `clean: true`, and repairs read
  "shut down". After the restart:
  - the note arrives;
  - the turn completes;
  - the record is gone.
- A message queued during a turn survives a clean restart and is delivered
  exactly once, after the note.
- A child mid-request with an idle parent: after the restart the child
  continues, and its reply reaches the parent exactly once. No `was stopped`
  reply is sent.
- A root awaiting a child in a foreground script: both resume, and the root's
  note names the child's request.
- A host dropped without `close` (a simulated crash) leaves `clean: false` and
  resumes. A third consecutive crash is not honored and shows the notice.
- A record older than 24 hours, an unknown version and `--no-resume` are each
  not honored.
- A journal held by another writer is skipped and its record left alone. An
  ordinary `open_and_load` consumes the record. A read-only load does not.
- An active goal stays active after resuming. A plain reopen still pauses it.
- A lost background task appears in the note. An idle conversation whose only
  work was a background task gets just the tasks line.
- Against the real binary (`crates/cli/tests/lifecycle.rs`): `SIGTERM` a
  `bruh daemon` in the middle of a turn, start it again, and see the turn
  resumed over the socket without any client opening it.

## Considered and rejected

- **Journal facts (`work began`, `work settled`) instead of a record next to
  the journal.** This adds two records to every turn forever. Startup would still
  need an index to avoid reading every journal. And queued input is not history,
  so it does not belong in the journal.
- **One registry file for the whole host.** Two hosts sharing a session
  directory would contend for it. A record per journal is guarded by the lease,
  which already decides who owns the conversation.
- **Resuming without a note (`begin_work`).** The model would read
  `(interrupted by the user)` and conclude the human had stopped it. Lost tasks
  and in-flight child requests would be invisible to it.
- **Re-running the interrupted calls.** That contradicts "no operation is
  executed again". A half-finished `git rebase` or deploy is not idempotent.
- **Resuming only when someone next opens the conversation.** An agent working
  alone would stay stopped until somebody looked. Startup resumption and lazy
  opens share one path anyway.
- **Draining alone.** Draining does nothing for a crash, and a long turn would
  block every upgrade.
- **No bounds.** Each restart from `Restart=on-failure` would rerun the work
  that crashed the host. Work resumed after days might act on a world that has
  changed since.
