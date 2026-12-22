# Live session forks

A fork captures one accepted conversation prefix and creates an independently
owned session. The source can be generating, running tools, waiting on handed-off
work, checking a stop condition, or compacting. It is not interrupted and the fork
is not queued behind its turn. [RFC 0020](../rfcs/0020-live-session-forks.md)
records the decision and alternatives.

## Capture

Core exposes a cloneable read-only snapshot handle. Capture returns an immutable
record prefix together with one coherent publication's source incarnation,
generation, journal identity if any, effective provider/model/effort, and cwd.
Source incarnation is distinct across runtime restarts; publication plus logical
record count identifies the cutoff. Pending desired settings are not effective
settings.

Only accepted publications are visible: an entire grouped commit and its plugin
projections are present or absent. Rejected preflight work, failed appends,
streaming deltas, queued input/actions, and unaccepted auxiliary proposals are not
included. Initial empty, deferred-journal, and persistence-free agents also have
snapshots. Metadata changes and session installation publish a coherent envelope,
even without additional conversation records.

Capture neither borrows the running agent across an await nor acquires its source
writer. Publication and capture locks do not span full-history copying, IO,
replay, or provider work. A captured prefix remains valid after source appends,
compaction, replacement, or close. Data retention does not retain the source's
execution owner.

Reading an actively written JSONL file is not this contract: bytes can become
readable before sync and runtime acceptance. In-process live forks use published
snapshots. Existing saved-session CLI forks remain read-only source replay;
exact cross-process live capture requires an explicit owner/snapshot protocol.

## Persistence and reconstruction

`bruh-session-store` stages the complete captured logical prefix through the
shared journal codec, outside catalog discovery, with private permissions. It
publishes a new destination without overwriting an existing journal and records
source/cutoff/settings provenance in a local fork metadata sidecar. The source
journal, metadata, writer lease, and live state are never changed. The staged
copy holds one line per record, not one grouped batch: no reader but the fork's
own validation, which reads it complete, sees it before publication, and
separate lines keep its replay parallel, where a single line of a long history
could be decoded by only one thread.

A published destination contains a complete, independently resumable prefix,
never a discovered header-only partial copy. Catalog failure after publication
reports the recoverable destination identity; it is not permission to delete or
repeat a committed fork. Staging cleanup removes only job-owned unpublished data.

Reconstruction uses the ordinary fresh root-session factory: fresh registries,
plugins, task tables, inboxes, agent trees, cancellation scopes, and managed
resource owners. A cloned source registry or runtime is not a fork factory.
Required plugin namespaces must be available; otherwise construction fails
visibly. Shared immutable configuration/provider clients may follow their normal
concurrency policy, but captured session-bound executors cannot be reused.

Attach the destination writer before replay. Existing replay closes unanswered
tool calls only in the destination with conservative may-have-run results and
pauses inherited active goals. No old tool call is automatically executed, no
source operation is stopped, and no source agent request is reissued. Historical
background receipts convey no authority over destination or source tasks.

The codec's durable replay projection is authoritative. Do not preserve skipped
live-only Item images/presentations in the first fork and silently lose them on
reopen. Durable execution presentations and immutable uploaded object references
retain ordinary replay behavior. Ordinary file paths remain shared mutable files;
a fork is not a filesystem snapshot or a Git worktree. A fork gets a fresh
[scratchpad](scratchpad.md), without copying files or rewriting inherited paths;
those paths still refer to the source's shared mutable files, not cutoff-time
snapshots.

The new canonical journal path supplies a fresh provider-routing identity. Current
effective settings and cwd are inherited; effort remains available on reopen via
fork metadata when no newer frontend settings override exists. No source queued
selection or stale header default replaces captured settings.

Historical usage records remain intact. They are inherited accounting, not newly
incurred spend. Destination prompt measurement is unknown until a destination
request measures it; replay must not invent a new measurement from inherited
usage. Family-wide totals cannot sum inherited spend once for every fork.

## Operation identity

Model-facing task receipts and controls use owner-qualified opaque string handles.
Internal per-owner numeric task IDs may remain implementation details. A copied
handle cannot collect, cancel, or observe another owner's task, including when
both tables have internal task 1. A fork copies its source's journal facts, but
never its tasks: the facts name the journal that wrote them. Only a restart of
the same session keeps the handles its journal recorded
([lifecycle](lifecycle.md#background-tasks-across-a-restart)). Bare legacy numeric
controls fail explicitly rather than resolving to unrelated work. This applies
to direct tools, scripts, task lists, and completion notifications.

## User entry points and ownership

The first slice is **Fork and open**, not automatic initial-input replay. It opens
an independent composer; the human's next ordinary Send targets the new inbox.
The fork does not automatically regenerate the source's pending answer. Unsent
source drafts and queued input remain with the source.

Web offers a Fork action during generation and tool execution. An application-
owned job pins the snapshot before asynchronous construction, survives an HTTP
request dropping, and returns the same destination for a retry of the same
creation key. Persisted provenance prevents a lost response creating another
fork. Invalid/expired/conflicting keys do not silently become new requests.
Opening the fork leaves the source hosted and running; another tab can keep
watching it.

TUI `:fork` likewise runs outside the source agent's action queue. The frontend
retains multiple independently owned session runners and switches views, not the
source agent's journal. `:live` selects those live sessions. Input, drafts,
streamed output, Stop, task notifications, diagnostics, and agents stay associated
with their owning session. Existing saved-session resume remains an explicitly
in-place action; selecting an already hosted live session focuses that view
instead of trying to acquire its writer again.

Closing either session ends only its own subtree. Quitting the host performs
bounded graceful-then-hard teardown for every hosted session and construction
job. Source close after capture does not invalidate the fork data. Cancelling
setup cannot signal the source; after adoption, the new session is controlled
through its own Stop/Close lifecycle. Setup cancellation competes with a single
prepublication gate before either destination file is installed. If cancellation
wins, staging is discarded without publishing; if publication has already begun,
a complete recoverable destination may remain. Blocking staging IO may finish
before observing cancellation and is subject to bounded host shutdown.

Construction can cost IO, replay, and resource setup time. It must not wait for
source model/tool work or add an unnecessary source completion/catalog barrier.
Progress and real resource/provider admission waits remain visible. Concurrent
construction and retained snapshots are bounded; overload is explicit.

Fork-and-send with durable initial-input idempotency, arbitrary historical
cutoffs, cross-process live capture, child-root promotion, agent-tree cloning,
and workspace isolation are separate extensions, not implied by the first slice.

## Verification

Deterministic tests hold source provider/tool/auxiliary work open while a fork
captures, persists, replays, accepts new input, and submits its own provider
request. Additional tests cover grouped publication/metadata races, failure before
and after destination publication, codec fidelity, task-ID collisions, duplicate
creation requests, stale UI completions, independent shutdown, and source history
remaining untouched by destination repairs or input.
