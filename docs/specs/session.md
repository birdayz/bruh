# Sessions

## Backend selection

`--storage jsonl|sqlite-jsonl` selects the implementation at the CLI boundary.
`sqlite-jsonl` is the default, including when no flag is passed; `--storage jsonl`
selects journals without a metadata database. The SQLite catalog remains
experimental. Core and TUI
receive the same storage traits regardless of the choice. Both backends use the
current version-3 journal codec, private files, durable appends, and the same
per-journal writer lease. Backend selection never enables a historical reader.
The printed resume command includes the selected backend. `--no-session` overrides
persistence for either backend and read-only resume does not initialize a catalog.

The JSONL-only backend never opens, creates, or modifies `state.sqlite` or mutable
catalog metadata sidecars. Immutable fork provenance/settings use the shared fork
sidecar under either backend; they are not a naming/activity catalog. It scans
journal headers for listing/filtering, sorts by activity/path,
and returns bounded keyset pages; unlike SQLite, each page requires a filesystem
scan. Explicit external paths opened/created in this process are included in that
process's picker, not durably registered. Its metadata has no names/revisions;
rename and clear fail explicitly with instructions to use `sqlite-jsonl`.
SQLite names are left untouched and become visible again when that backend is
selected. Switching backends needs no journal conversion; SQLite reconciliation
catches up appends made by JSONL-only writers without overwriting names.

`--storage` also applies to `storage migrate`: JSONL-only migration converts files
without touching a database. With no explicit paths, it scans default journals;
SQLite migration also includes catalog-registered external paths and updates the
catalog. Both retain the same backup/retry safety guarantees.

## Provider instances

Session metadata retains the selected provider as the structured pair
`{"type":"anthropic","name":"default"}`. The type identifies its adapter and the
name identifies one configured instance of that adapter. Bare strings are not
accepted in session metadata. Resume requires that exact pair to be available;
it does not choose a different instance or silently fall back to another type.
Saved settings, fork snapshots, and auxiliary diagnostics preserve the same pair.
Provider-owned opaque wire tags remain adapter-defined strings, not instance IDs.

Frontends restore selection before readiness checks or the first model request.
CLI `--resume` uses the loaded journal's exact provider and model rather than the
global picker selection. Explicit `--provider` intentionally chooses that
provider's defaults instead; explicit `--model` overrides the saved model without
replacing the saved provider. Explicit effort wins, fork provenance otherwise
restores its captured effort, and ordinary journals use the restored model's
own effort default rather than an unrelated global selection's effort. Reopening
a daemon conversation always restores its saved provider and model; the daemon's
startup selection applies only to new conversations. The daemon validates that
its startup provider identity is configured, but checks readiness only when
constructing a session for that selected instance. Unused startup-account credentials cannot
block restoring an available saved account. Missing or unavailable saved instances
fail instead of choosing another account. Resume selection and replay use the
same authoritative journal load, with a continued writer's lease held throughout;
an earlier metadata observation alone cannot authorize a later different journal.
Core replay remains caller-selected: `Agent::resume` restores records, not a
provider or model. The frontend must resolve and install the saved selection
before handing it those records.

A host or frontend that continues a journal (`--resume`, the picker, a
session switch) hands the records to `Agent::recover` instead, which also
continues a turn that was cut off ([lifecycle](lifecycle.md#durable-turns-in-the-frontends-that-own-their-work)).
A fork and a one-shot run use `resume`, which ends a cut-off turn as stopped.

## Provider routing identity

**implemented.** Saved conversations derive an opaque provider-routing identity as
SHA-256 of the writer's canonical journal path. Paths already define local
session identity; this needs no new journal record or migration and also works
for existing journals. Reopening the same path, switching away and back, or
changing storage backends preserves affinity. A fork at a different path gets a
different identity. Changing a catalog display name does not change the path;
moving/copying the journal to a different path does change identity. The path
itself is not sent to the provider.

Without a writer, conversation state owns a random identity: stable across
steps, retries and compaction, distinct for independent conversations even when
they share a provider client. Loading history without attaching a writer creates
a new in-memory identity; persistence-free replay cannot promise restart affinity.
The identity is request metadata, never a system instruction or history Item.

## Durable inbox and working index

**implemented** in `bruh-session-store` for both local backends
([RFC 0035](../rfcs/0035-durable-execution.md)). Neither lives in the journal:
producers write without holding its lease.

- Inbox: `<journal>.inbox/<id>.json`, one `StoredInput` per file, directory 0700
  and files 0600. `put` is insert-if-absent: ids are `[A-Za-z0-9._:-]`, at most
  128 bytes; the entry is written to a `*.tmp` file, synced, hard-linked into
  place (never replacing) and the directory synced. `list` is ordered by
  `(seq, id)`, ignores `*.tmp` leftovers of a crash and names a malformed file in
  its error. `remove` ignores missing ids.
- Working index: one marker per journal in `<sessions root>/.working/`, named by
  the FNV-1a 64 hash (hex) of the canonical journal path, containing that path.
  `set_working(true)` and every `put` create it (before the entry, so a crash
  leaves a stale marker, never an unindexed entry). `set_working(false)`
  removes it only if the inbox is empty. Marker removal and publication both
  lock the inbox directory, independent of the journal lease, so a producer
  cannot publish an entry while a marker is being removed. `forget_working`
  decides under a journal lease that excludes writers: it loads the journal
  without repairing its tail and removes the marker
  only if the fold needs no work (`Durable::needs_work_at`) and the inbox is
  empty; a journal another writer holds is left alone, its executor keeps its
  marker. A check made without the lease is never acted on, since a turn can
  start between the check and the removal.
  `SessionStore::working` lists the journals whose marker names a file that exists
  and deletes the other markers. Agent journals under `sessions/agents/…` use the
  index of the nearest enclosing `sessions` directory; an unlisted journal outside
  one keeps `.working` beside it. The catalog never discovers `.working` or
  `*.inbox`.
- `DeferredWriter` forwards both; `set_working` before the journal exists is
  remembered and applied when it is created.

**Proved** for one journal’s inbox, `InputAccepted` and `RequestDiscarded` at model
step boundaries, over successful ordinary or admitted local puts, acceptances,
discards, failed fences, exits, restores and reloads. The proof does not cover
[local preparations before final admission or after uncertain rollback](agents.md#requests-notes-and-replies).
Within that scope, an entry
enters history at most once
([`Bruh.Durable.Inbox.accepted_once`](../../proofs/Bruh/Durable/Inbox.lean));
an entry that was put has been accepted, was dropped on purpose (withdrawn,
cleared, refused by its plugin, its conversation replaced) or is still in the
store
([`Bruh.Durable.Inbox.never_lost`](../../proofs/Bruh/Durable/Inbox.lean));
and while an executor has the journal open its queue holds exactly the stored
entries neither accepted nor discarded, except for requests parked by this
executor after it could not confirm their discard
([`Bruh.Durable.Inbox.queue_is_unaccepted_store`](../../proofs/Bruh/Durable/Inbox.lean));
and an executor that reloads its own journal keeps every queued entry that has
its copy in the store queued and stored, and drops none of them
([`Bruh.Durable.Inbox.reload_keeps_queued`](../../proofs/Bruh/Durable/Inbox.lean)).
A committed request discard suppresses only that durable input, even if its
file survives removal and the executor restarts. A failed disposition parks
the stored input outside the live queue, including across same-journal reloads.
After a restart the recovered journal decides: retry if no fence survived,
otherwise suppress the input
([`Bruh.Durable.Inbox.fenced_file_stays_suppressed`](../../proofs/Bruh/Durable/Inbox.lean),
[`Bruh.Durable.Inbox.parked_restart`](../../proofs/Bruh/Durable/Inbox.lean)).
The model treats other intentional discards as successful removal. Its inbox
steps do not model publishing the rejection or resolving the waiting agent.
Input queued without a copy, because the journal has no durable inbox or the
write failed before publishing, is not in the model. For an ordinary push or
a local message that passes final admission, a failed put still queues the
live input with its assigned id. A reload drops pending human input only if
no durable inbox id was assigned for that journal.
On the journal's side an id is accepted exactly when a decoded `InputAccepted`
fact names it. A wire `InputAccepted` carrying discard metadata decodes as
`RequestDiscarded` instead. Nothing undoes acceptance
([`Bruh.Durable.fold_accepted`](../../proofs/Bruh/Durable/Fold.lean)).
These claims cover ordinary input. An [awaited agent reply](agents.md#durable-agents)
can be staged without a live queue entry and accepted in a tool-result batch.
The model has one executor at a time, whose queue every ordinary put goes through, takes
an input and its `InputAccepted` as one batch, and restores into an empty queue
as a new process does, or beside what is queued on a reload. It takes a put as
one step. A separate proof splits the put into reservation, file publication
and enqueue: even when a live reload of the same journal intervenes, that
entry can be accepted at most once
([`Bruh.Durable.Inbox.Overlap.accepted_at_most_once`](../../proofs/Bruh/Durable/Inbox.lean)).
The order of entries is not modelled, nor is the working index.
When an agent reloads its own journal, queued durable inputs neither accepted
nor explicitly discarded keep their relative order and delivery IDs. The agent
inserts other eligible entries (excluding parked requests)
from that journal's durable inbox according to the
[replay placement rule](input.md#draining-and-waking). A producer already
putting an entry for that conversation owns enqueueing that id, even if the
write has made it visible but has not reported success. A reload keeps that
ownership with the producer, including for generation-scoped input. Replacing
the conversation invalidates that ownership: a subsequent restore may claim
the stored entry, in which case the original producer does not enqueue it. A
prepared local agent send additionally requires final admission after the put;
its temporary ownership keeps same-inbox reload from claiming the copy while
admission or rollback is still pending.

A history-only copy or fork keeps the source records, but not responsibility
for its unanswered agent requests. When the source still owes replies, the
destination adds a durable `CopiedHistory` fact after the copied prefix. It
clears those reply obligations without claiming the source delivered them.
On disk this is an empty `InputAccepted` fact with a copy scope field:
older v3 readers still open the journal and ignore the scope. Continuing
in place does not add this fact.

## SQLite catalog

**Experimental local backend.** SQLite + JSONL is an experiment, not a promise of
format/API stability. The core storage boundary is not experimental: only neutral
contracts and data cross it. SQLite permits concurrent readers but serializes
writers across processes, even for different sessions/rows. Transactions must stay
short and never encompass model/tool execution or filesystem discovery. This
backend is for local filesystems, not a database shared over a network filesystem.

A session's conversation is an append-only JSONL journal (the application WAL)
under `~/.bruh/sessions`. With `sqlite-jsonl`, mutable session metadata lives in one
`~/.bruh/state.sqlite` database. These are separate authorities: the journal owns
conversation records; SQLite owns manual names and metadata revisions. These
mutable catalog facts have no per-session sidecars. A fork also retains its
immutable provenance/settings sidecar, independently of the selected backend.
Deleting the database loses names, even though catalog facts can be rediscovered
from the journals. Back up the journals, fork sidecars, and database.

Core contains only the `SessionStore`/`SessionWriter` contracts and their neutral
request/result types. The agent holds a boxed writer trait. No storage codec,
format version, file constructor, recovery policy, or migration lives in core,
even in its tests: agent tests use an in-memory recording writer. SQLite and all
journal I/O live in `bruh-session-store`, including read-only replay. FTS, vector
search and indexed checkpoint replay remain separate follow-up work.

SQLite uses WAL mode, FULL synchronous commits, a bounded busy timeout and
versioned schema migrations. Its `-wal`/`-shm` companions are SQLite bookkeeping,
not replacements for the JSONL journal. New database and journal files are private
(0600 on Unix); new storage directories are private (0700).

A local writer exclusively locks its journal before opening it. A journal another
writer holds fails to open with core's `session::InUse` in the error chain, so a
frontend can say the session is open elsewhere rather than report a broken
journal; reading it with `load` takes no lease. A lease ends when its owner
lets go, not when the last copy of its descriptor closes: a child forked to run a
command holds a copy of every descriptor until it execs, and that must not refuse
the next writer. These leases are
cooperative; older binaries and external editors do not participate. Writers check
file identity before and after appends and reject a detected path replacement
rather than silently recording into an unlinked journal. Creation refuses
to overwrite an existing journal. Each journal group is flushed and synced at its own recovery boundary. This
does not wait for, or depend on, a catalog update. Within an active turn the
writer coalesces derived activity and fingerprint observations, publishing the
latest at turn settlement or an explicit writer sync. Registration, names and
revisions, and the separate working index are not deferred. If a synchronous
observation fails after a journal write, the partial success is reported
explicitly; it never undoes or repeats a committed record. Closing tries a
best-effort flush without waiting for a busy database; if it fails, reconciliation
repairs the stale observation. Startup
reconciliation repairs derived catalog facts, discovers current-format journals
without rewriting them, and marks missing or unsupported files unavailable without
discarding names. Historical files are never automatically converted.
Only changed/new files need their headers read; imports commit in 500-row batches,
without holding a write transaction during filesystem discovery. Patches compare
the observed fingerprint so delayed reconciliation cannot overwrite newer writer
observations. Files with malformed or missing headers are skipped, not imported
as empty conversations. Reconciliation does not overwrite
manual metadata. External changes are discovered on the next startup or explicit
catalog refresh; normal keyset pages do not crawl the filesystem.

Catalog order is `(activity DESC, path DESC)` with global and project indexes.
Paths remain the local stable identity in this initial interface. A cursor binds
the key to its filters. Pages are bounded; no OFFSET and no transcript reads.
Live activity can move entries ahead of an existing cursor; refresh starts a new
traversal. Rename does not change conversation activity.

An empty full-screen root conversation shows the model and reasoning effort
(`default` if no level is known), with Ctrl-P to change them. As in the
status bar, [queued settings](input.md) are marked `(pending)`. The selection
takes priority over the heading when the setup greeting leaves only two
transcript rows. The opening frame does not guess the selection. On narrow
screens, the bar keeps the phase intact and drops the provider prefix, then
the cumulative token counts, before shortening the model. A pending model
and effort can share one marker.

**implemented.** Inline interactive startup presents a welcome block with a highlighted
`bruh` heading and version, the selected model and working directory, the session
path, and loaded instruction paths under a single `instructions` label. A light
left-hand border groups the rows without imposing a fixed width on paths. Labels
are dim; paths remain readable. The footer points to `:help` and Ctrl-D to quit.
Blank rows separate the block from the shell and conversation. Provider metadata
is not a first-paint barrier: the initial status shows the selected effort (or
`default`) and unknown context capacity. A frontend-owned background lookup fills
in capacity and default effort without changing the selection. Its results are
bound to the starting session generation and provider/model; stale results cannot
overwrite a resumed session or a different model, and a later explicit effort
selection wins. Panels continue consuming metadata updates, and quitting cancels
the lookup without waiting for the network. Plain and one-shot startup retain the
simple `session` line. Startup and in-process session boundaries abbreviate paths
beneath the user's home directory with `~/`, like context-file paths. Other paths
are displayed unchanged; the stored session path is unchanged.

**implemented.** Interceptor-owned model calls are logged as `auxiliary` records.
The record names the call's purpose, provider instance and model, measures the system prompt and
provider-neutral request/response shapes, and records either usage or the full
error chain. It deliberately stores counts and byte sizes rather than another
copy of conversation text. Failed calls are recorded too; otherwise a failed
compaction leaves no durable evidence beyond what happened to be visible in the
frontend. Provider errors may add bounded wire-shape diagnostics, but never raw
SSE payloads.

`usage` records remain the sole input to resumed cost accounting. Usage repeated
inside a successful `auxiliary` record is diagnostic context and is not counted
a second time. A failed auxiliary response that was measurable still appends one
`usage` record; failure must not make spent tokens disappear.

## Creation

**implemented.** A fresh default session (no `--session`, no `--resume`) creates
its journal lazily, at its first conversation record (an item or a compaction).
Launching and quitting, or only opening panels, leaves nothing on disk and in the
catalog. Records that arrive earlier (plugin facts, say) are held in memory and
committed in the same group as that first conversation record, so the journal
reads exactly as if it had been created at startup. The startup `session` line
already names the path the journal will have.

An explicit `--session` path and a startup fork are created at startup, so an
existing path is refused before anything runs. Interactive forks are also
deliberate persistent sessions: construction stages a complete independent prefix
and publishes it without overwriting an existing destination.

Until it exists, the session has no durable catalog entry and reads as unnamed.
The terminal can still pick another hosted conversation with a deferred journal. Naming it (`:name <text>`, or `:name -`) is a deliberate request to keep
it: the journal is created first, then renamed. On the JSONL-only backend the
journal is still created before the rename is refused. Switching away from a
session that was never created discards nothing.

## Forking

[Interactive forks](forks.md) copy one accepted publication into a new
conversation. The source keeps running, and the frontend opens the fork without
submitting input.

## Switching

**implemented.** In the terminal UI, Ctrl-S opens the session picker. The picker
lists metadata newest first, showing a manual name when present and the filename
otherwise. The socket catalog also lists path-bearing hosted conversations whose
journals are not yet written and external journals the host already knows. On default `bruh`'s
[embedded host](daemon.md#the-embedded-host), Enter joins an already hosted
session without stopping either conversation. For an unopened journal it asks
the host to unload the current session and resume the selected one at the next
idle boundary. Escape or Ctrl-S dismisses the picker. `/` fuzzy-searches manual names in the frontend;
the store gains no search query.
The responsive table, current-session marker, metadata preview and shared panel
styles are specified in [Terminal panels](panels.md).

An [attached terminal](daemon.md#the-attached-terminal) instead joins the selected
conversation on its daemon immediately. Its agents, queued input and running work
are not reopened or replaced, and the previous session continues unchanged.
Selecting the current session reloads it, either way.

A resume installs the session only while the agent is idle. The
selected log's provider and model metadata are restored before its items. A
backend may also supply saved explicit effort through `SessionStore::saved_effort`;
ordinary journals return
`None`, while fork metadata retains the captured effort. This optional metadata
is read before the atomic session installation; a failed read leaves the current
session unchanged. Provider/model identity remains in the journal header, not
this optional hook. `SessionStore::context_measurement_start` optionally marks a
logical-record prefix as inherited: only main usage after that prefix can restore
a current prompt measurement. Ordinary journals start at zero. All usage records
still seed historical accounting. Unanswered tool calls are repaired and appended
to that same log, and future items continue there. Existing terminal scrollback is not erased: it is terminal
history, not agent state. The resumed transcript is emitted below a session
boundary while the agent itself retains only the selected conversation.

Ctrl-S during a running turn does not interrupt that turn.

### Agent-initiated switching

`sessions.switch` (see [Scripting](scripting.md#switching-sessions)) replaces
the active session cleanly at the end of the issuing turn without exiting the
host process or restarting shared services (`ConfigHub`, `Providers`,
`SessionStore`, `VaultHub`, shared `HostMcp`):

1. **Prepare target (non-destructive on source):** acquire and pin the target
   session (or reuse it if already live in the host's `Hub`), validate its effective saved `{provider, model, effort}`,
   and verify its saved working directory exists. Do not start the target's
   driver, browser, or handoff turn yet. If preparation fails, the outgoing
   session remains intact and receives the failure notice/feedback.
2. **Point of no return and bounded 10 s teardown:** reject new input on the
   outgoing session, flush usage and settled facts strictly to its own journal,
   revoke its messaging endpoint, and gracefully terminate its session-owned
   process groups (`SIGTERM`) and active child agents under one shared 10 s
   deadline before escalating to `SIGKILL` and aborting remaining operations.
   Once teardown outlasts 300 ms, interactive frontends show a live reverse
   countdown (`10s → 0s`) with active process/agent counts; after `0s`, show
   `finishing…` while final handles drop. Pressing `Esc` (or triggering the
   web force-switch action) during teardown skips the remaining wait and
   escalates immediately to `SIGKILL`, never leaking into the destination.
3. **Activate target and close source:** activate the target with its saved
   `cwd` and context files, enqueue any provenance-wrapped `handoff` as
   agent-origin input, and release the outgoing session's resources and writer
   lease (its `.jsonl` journal stays preserved on disk). On exit, the printed
   resume hint names the final active session. The interactive terminal's
   embedded host and the daemon run it server-side
   ([Daemon](daemon.md#agent-initiated-switching)); the plain line reader runs
   it in process.

## Resume cost

**implemented.** Resuming touches each journal byte about once. Continuing a
journal is one `SessionStore::open_and_load`: the local backends replay while
taking the writer lease rather than reading the file once to open it and again
to load it, and refuse a malformed journal before truncating a torn tail. Other
backends inherit an open-then-load default. Reloading the current session reads
only its header metadata; its records are already in memory.

The journal reader decodes shares of the file on several threads and visits the
records in file order, so its records, its torn-tail handling and the first
failure it reports (with that record's byte offset) are those of a
line-at-a-time reader. Each thread holds about one read block of raw bytes
besides the record in hand. Records written in this codec's own field order
decode without serde's intermediate buffering; any other spelling falls back to
the derived decoders, whose answer is authoritative.

Replay hands the loaded records to the session without copying them. Commands'
published snapshot shares that log until the session next appends, which copies
it once. A replaying record handler gets the base conversation built only if it
asks for it. Switching frees the session left behind off the switch's path.

The terminal UI starts compiling the syntax grammars a restored transcript's
presentations need, including languages fenced inside Markdown, while it sets up
the terminal, and encodes transcript rows for the terminal on several threads.

## Naming

### Automatic names

Persistent root sessions on a name-capable backend are named automatically.
Application root wiring enables this policy; child agents do not opt in.
Naming is preemptible idle maintenance after conversational work, not an
inbox action, assistant turn, or reason to delay new human input. It uses
the current provider and model at the model's least advertised effort (the
session's own effort when the model advertises none) in a small auxiliary
request: a short naming system prompt, no tools, and one user message
holding the instruction, the current automatic title and a bounded [naming
excerpt](#naming-excerpt). It never resends the conversation's context. The
model may return `{"name":null}` when the task is still vague or the current
title is already appropriate. A non-null name should be concise, specific,
in the conversation's language, and materially better than the current
automatic title. No proposed tool call is executed.

Try after the first completed human turn. While unnamed, another human turn may
justify another attempt; after a name exists, reassess after three additional
human turns. The backend persists the last attempted human-turn cursor, including
deferrals, errors, and cancellations, so reopening or auxiliary work cannot spin
another naming loop. Count original human inputs in the logical journal, not
compacted text or background/task messages. A fork counts only human inputs after
its inherited prefix; it does not acquire a title from the source before the new
conversation begins.

SQLite stores automatic eligibility and the attempt cursor alongside names.
Existing named sessions migrate as manually pinned; existing unnamed sessions
and new sessions are eligible. An explicit rename, clear, or generated `:name`
pins the manual choice and disables automatic replacement. Automatic metadata
operations are best-effort: they do not wait for the shared catalog mutex or
SQLite busy timeout, so cancelling background naming cannot leave new input queued
behind a five-second title write. Busy storage skips that attempt.
Automatic claims do not change the public name revision. Saving an automatic
result atomically checks that revision, eligibility, and its claimed cursor, so a
late result cannot replace a newer manual name or a newer automatic attempt.
Unsupported backends, JSONL-only, sessionless, and empty sessions issue no naming
model requests and
automatic maintenance never creates an otherwise empty deferred journal.
One-shot runs do not issue an automatic naming request or claim the attempt
cursor. The session remains eligible when next driven interactively; the usual
conditions still govern when it names itself.

New input/actions, Stop, and shutdown cancel a naming request immediately. Its
private deltas never become assistant output; auxiliary diagnostics and measurable
usage are still journaled/accounted on completion or cancellation. Naming has a
bounded timeout, creates no Started/TurnEnd/stop-check cycle, and emits a typed
session-name event only after a successful metadata update. Frontends check its
session identity/revision and preserve pending optimistic manual edits. Names
update the terminal status, window title and web conversation title without polling or
rewriting the conversation. A truncated first-message preview is only a display
fallback, never a persisted manual name.

### Naming excerpt

A name describes the human's task, so naming reads the human's words, not
the model's context. Resending the context would make every attempt cost the
whole conversation: hundreds of thousands of input tokens in a long session,
all of it uncached when a reopened session is named before its first main
turn, and a latency that grows toward naming's timeout. The excerpt is built
from the logical journal's original human inputs (so compaction cannot hide
them, and background or task messages never count as the task), each paired
with the last nonblank assistant message before the next human input as
its reply. It keeps the first human message, which usually states the task,
and the three latest, which carry the current direction, in journal order,
noting how many were left out between them. Each human message is clipped to
1,500 characters and each reply to 500, keeping the head and a shorter tail
around a `[…]` marker. Tool calls, tool output, reasoning, system prompt,
project instructions and tool definitions are never included. The input
is therefore bounded (under about 10,000 characters plus the instruction)
whatever the session's length. The excerpt is enclosed in `<conversation>`
markers and introduced as material to title, so instructions the human
gave the agent are not read as instructions to the namer. A fork's excerpt
includes the human inputs it inherited, since they state the task it continues,
although only its own inputs count toward when to try.

### Explicit names

The TUI status bar shows the current session name immediately before the
working directory (`name · ~/project`), only when a name is set. While the root
is attached to a remote computer, that computer and its directory take the
directory's place ([computers](computers.md#indicator)). Unnamed sessions
have no placeholder or extra separator. The frontend reads metadata at startup,
after a name command, and when switching sessions; it caches the label rather
than querying storage during rendering. Name and directory share the existing
bounded status-bar space and are clipped on narrow terminals.

The TUI also sets the terminal window/tab title to `<session name> - bruh`, or
`bruh` when unnamed. It follows the same immediate updates and failed-save
rollback as the status bar, including on startup and session switches. Control
characters are stripped before writing the title, and unchanged titles are not
resent on repaint. The previous title is saved and restored on exit where the
terminal supports the title stack. Plain output does not change the title.

At an idle prompt, `:name <text>` sets the current session's name and `:name -`
clears it. Names are manual only, trimmed, nonempty, at most 256 Unicode scalar
values, and contain no control characters. Renames use a metadata revision check
so a stale edit cannot silently overwrite a concurrent rename. They update only
SQLite, never rewrite the journal or call a model. A sessionless run reports that
there is no session to name. JSONL-only sessions are shown as unnamed and refuse
name changes. Both terminal and plain frontends support the command.

**implemented.** Bare `:name` asks the current provider/model to name the
session (core `Action::GenerateName`). It is an idle-only queued action like
`:compact`, cancellable with Escape, and requires at least one human input. The
request has the same bounded shape as automatic naming — current model
at its least advertised effort, a short naming system prompt, no tools, one
user message with the instruction and the [naming excerpt](#naming-excerpt)
— so its cost does not grow with the conversation. It sends no response
schema, because not every provider supports one. Instead the instruction
asks for exactly `{"name": "..."}`, which core parses strictly (one optional
Markdown code fence; unknown fields, tool calls or other items are rejected)
and passes through the ordinary name validation. The reply never enters
conversation history; its call is journaled as an `auxiliary` record with
purpose `session_name` and its usage is accounted. A failure saves nothing. The
name is saved with the same revision-checked rename as a manual name.

## Journal format and explicit migration

The sole runtime format is version 3. Its first line is
`{"format":"bruh-session","version":3,"meta":{"provider":{"type":"anthropic","name":"default"},"model":"…","cwd":"…"}}`.
Subsequent records use an envelope `{"kind":"item","data":{…}}`; the other kinds
are `usage`, `auxiliary_usage`, `auxiliary`, and `compacted` (whose data is an array of replacement
items). A neutral plugin fact is an item envelope with data
`{"type":"plugin","plugin":"skills","version":1,"payload":{…}}`; it is never
a provider-facing Item. An atomic `batch` envelope groups related records, such as
a successful tool result and its plugin facts. Replay returns the complete flattened
logical log as well as its current projections; see [plugins](plugins.md).
The neutral metadata type has no format version. Provider-owned opaque
values survive unchanged; transient images and tool presentations are not stored.

Replay requires a valid header and recognizes only current record kinds. Malformed
complete records are errors, not silently skipped history. An incomplete JSON
record at EOF without a terminating newline is the one recoverable case: reads
ignore it and a leased writer truncates that fragment before appending. A complete
record without a final newline is retained and terminated on open. After a failed
record write, the handle refuses further appends until reopened; it cannot append
another record onto an uncertain fragment. Usage and auxiliary records remain
separate from the latest conversation projection.

**Proved** for the file as bytes: whatever prefix of the appended bytes a
crash leaves, opening the journal for writing succeeds, leaves exactly the
first *k* appended lines and replays exactly their records
([`Bruh.Durable.Journal.reopen_prefix`](../../proofs/Bruh/Durable/Journal.lean));
after one interrupted append that is the journal as it was, or with the whole
new line
([`Bruh.Durable.Journal.reopen_after_crash`](../../proofs/Bruh/Durable/Journal.lean));
opening what an open left changes nothing, so a crash during that repair is
repaired the same way
([`Bruh.Durable.Journal.reopen_idempotent`](../../proofs/Bruh/Durable/Journal.lean));
and, one `append_records` being one line, the flattened log is the first *k*
batches, never part of one
([`Bruh.Durable.Journal.replay_whole_batches`](../../proofs/Bruh/Durable/Journal.lean)).
The model is the scan and the truncation over a list of bytes, after a
complete header line. It assumes three facts about the record codec (an
encoded record contains no newline, decodes to itself, and every proper prefix
of it reads as incomplete, neither as a record nor as malformed) and that a
crash leaves a prefix of what was appended. Damage that is not a prefix is not
repaired: the journal is refused, as above.

`bruh storage migrate [path ...]` is the one-shot, offline historical converter.
With no paths it visits the selected backend's known journals: default journals,
plus catalog-registered external paths when using `sqlite-jsonl`. Explicit paths select files, not directories. It runs before provider,
configuration, browser, or agent initialization. Stop old bruh processes first:
old writers do not participate in the new leases.

The converter changes journal codec versions, not provider identities. It requires
structured provider pairs in the source header and in auxiliary-call diagnostics;
historical bare-provider headers and diagnostics missing their provider identity
are unsupported and leave the source unchanged. No identity-aware migration is
provided: retain a backup for use with the older binary, or explicitly prepare
identities with knowledge of the original account before attempting conversion.
Neither runtime replay nor migration guesses an account from a provider type.

For supported identities, only the migration module understands version-1 flattened
records, untagged reasoning `raw` values, and version-2 envelopes. It preserves
record order, every compaction, usage and diagnostics, and tags old opaque reasoning
using the source header, including reasoning inside compactions. Unknown versions or malformed complete
records fail that file without replacing it; an incomplete final record is omitted
with an explicit diagnostic. Other files can still migrate; any failure makes the
command exit unsuccessfully.

Migration locks the source, writes and syncs a private replacement in the same
directory, saves an exact `<journal>.v1.bak` or `<journal>.v2.bak` backup without overwriting anything,
and atomically replaces the original path. An existing backup must be byte-for-byte
identical to the source to continue an interrupted conversion. The replacement
stays locked through catalog registration. Names and metadata revisions are
preserved. File replacement and SQLite are not one transaction: after a crash or
catalog failure, rerunning registers the already-current journal without converting
or appending again. Backups are never deleted automatically.

## Trajectory export (ATIF)

`bruh session atif <journal> [--out <path>]` writes the journal as one
[ATIF](https://harborframework.com) trajectory (Agent Trajectory Interchange
Format, `schema_version` `ATIF-v1.7`), the format Harbor and benchmark
boards read. It runs offline after (or while) a session runs: it opens no
catalog, provider, configuration or network, takes no lease and never writes
to the journal. A journal still being written exports up to its last complete
record. Without `--out` the JSON goes to stdout; with it, it is written to a
temporary file beside `<path>` and renamed into place, so a failed export
leaves no file behind. A journal that cannot be replayed is an error (nonzero
exit, nothing written).

The root object carries `agent` (`name` `bruh`, `version` the binary's
version, `model_name` the journal header's model, `extra.provider` its
`type/name`), `session_id` (the journal's file stem), `steps`,
`final_metrics` and, when the session created agents, `subagent_trajectories`.
It never sets `extra.partial`: the export is the complete journal, and a run
that was cut off ends where its journal ends.

Steps follow the full logical log in journal order, including conversation a
later compaction replaced:

- A human message is a `user` step. A message from another agent or session
  (origin `agent`) is a `user` step with `extra.origin` `agent`. A runtime
  message (origin `runtime`: notices, goal checks) is a `system` step.
- One model round trip is one `agent` step: its text in `message`, its
  reasoning text in `reasoning_content`, its calls in `tool_calls` (arguments
  parsed as JSON; an argument string that is not a JSON object is kept as
  `{"raw": text}` or `{"value": json}`), and the results of those calls in
  `observation.results` with `source_call_id`, the result text as `content`
  and `extra` `is_error`, `elapsed_ms` and `synthetic` where known. The
  round trip's usage record closes the step and becomes its `metrics`
  (`prompt_tokens` = whole prompt, `cached_tokens`, `completion_tokens`, and
  `extra` `cache_write`, `reasoning`, `elapsed_ms`, `ttft_ms`);
  `llm_call_count` is 1. A round trip without a usage record (the run stopped
  during it) is closed at the end without metrics.
- Calls nested in a tool call (a `script`'s `bash`, `read`, `edit` and so
  on, from its execution record) ride on that call's result as
  `extra.nested_calls`: each with `name`, `arguments`, the recorded
  `result` excerpt, `is_error` and `elapsed_ms`, and `extra.omitted_calls`
  when calls past the itemized prefix were only counted. They are what the
  harness did, not separate model calls. Execution records pair with results
  in journal order, never by call id alone (a provider may reuse an id in a
  later round trip): a record belongs to the latest result of its id. A
  script running across agent boundaries (in the background, or yielded)
  writes one cumulative snapshot per boundary after its receipt; each
  replaces what the one before attached, so the result carries the last. A
  record written before any result of its id waits for that result.
- A compaction is a `system` step whose `message` is the summary that
  replaced the conversation (`context compacted` when the replacement holds
  none), with `extra.compaction` true and `extra.items_kept`.
- Plugin facts, durable execution facts and images are not exported (images
  are not journaled).

`final_metrics` totals the main round trips (`total_prompt_tokens`,
`total_completion_tokens`, `total_cached_tokens`, `total_steps`) and keeps
auxiliary calls (titles, classifiers) apart in `extra`.

Agents the session created are read from the journal's agents directory
(`agents/<journal stem>/agents.json`, [agents](agents.md#persistence)), each
from its journal file in that directory, and embedded flat in the root's
`subagent_trajectories` in creation order, deleted ones included. Each is a
complete trajectory of its own, mapped the same way, with `trajectory_id`
`<name>-<created>` (unique within the session), the root's `session_id`, and
`extra` `name`, `parent` and `created`. A manifest or child journal that
cannot be read is reported on stderr and that agent is left out; the root
trajectory is still written.
